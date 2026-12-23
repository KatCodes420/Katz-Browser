use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use fancy_regex::{Regex, RegexBuilder};

const MAX_ARRAY_LENGTH: usize = 1_000_000;
const MAX_ARRAY_JOIN_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_SOURCE_SIZE: usize = 2 * 1024 * 1024;
const MAX_PROTOTYPE_CHAIN_DEPTH: usize = 256;

pub struct ObjectValue {
    properties: HashMap<String, Value>,
    accessors: HashMap<String, HostAccessorDescriptor>,
    prototype: Option<Value>,
    frozen: std::cell::Cell<bool>,
    non_enumerable: HashSet<String>,
}

pub struct ArrayValue {
    elements: RefCell<Vec<Value>>,
    properties: RefCell<HashMap<String, Value>>,
    holes: RefCell<HashSet<usize>>,
    frozen: std::cell::Cell<bool>,
    non_enumerable: RefCell<HashSet<String>>,
    prototype: RefCell<Option<Value>>,
}

type HostCallback = dyn Fn(&[Value]) -> Result<Value, JsError>;
type ContextHostCallback = dyn for<'a> Fn(&[Value], &mut CallContext<'a>) -> Result<Value, JsError>;
type ConstructorHostCallback = dyn Fn(&[Value]) -> Result<Value, JsError>;

#[derive(Clone, Copy, Debug)]
enum DataViewElementKind {
    Int8,
    Uint8,
    Int16,
    Uint16,
    Int32,
    Uint32,
    Float32,
    Float64,
}

enum NativeFunctionKind {
    ArrayPush(Rc<ArrayValue>),
    ArrayPop(Rc<ArrayValue>),
    ArraySome(Rc<ArrayValue>),
    ArrayFind(Rc<ArrayValue>),
    ArrayPrototypeShift,
    ArrayPrototypeSplice,
    ArrayPrototypeIndexOf,
    ArrayPrototypeIncludes,
    ArrayPrototypeSlice,
    ArrayPrototypeConcat,
    ArrayPrototypeForEach,
    ArrayPrototypeMap,
    ArrayPrototypeFilter,
    ArrayPrototypeSort,
    ArrayPrototypeJoin,
    StringCharAt(String),
    StringCharCodeAt(String),
    StringIndexOf(String),
    StringLastIndexOf(String),
    StringMatch(String),
    StringPrototypeMatch,
    StringSlice(String),
    StringPrototypeSlice,
    StringSubstring(String),
    StringPrototypeSubstring,
    StringToLowerCase(String),
    StringToUpperCase(String),
    FunctionPrototypeToString,
    FunctionPrototypeCall,
    FunctionPrototypeApply,
    FunctionPrototypeBind,
    StringPrototypeToString,
    FunctionCall(Value),
    FunctionApply(Value),
    FunctionBind(Value),
    BoundFunction {
        target: Value,
        bound_this: Value,
        bound_arguments: Vec<Value>,
    },
    StringSplit(String),
    StringReplace(String),
    Host(Rc<HostCallback>),
    HostWithContext(Rc<ContextHostCallback>),
    HostConstructor(Rc<ConstructorHostCallback>),
    RegExpConstructor,
    RegExpPrototypeTest,
    RegExpPrototypeExec,
    NumberConstructor,
    NumberPrototypeToString,
    NumberPrototypeValueOf,
    ArrayConstructor(Rc<RefCell<Value>>),
    Uint8ArrayConstructor(Rc<RefCell<Value>>),
    SetConstructor(Rc<RefCell<Value>>),
    SetPrototypeAdd,
    SetPrototypeHas,
    SetPrototypeDelete,
    SetPrototypeClear,
    Uint8ArrayPrototypeSlice,
    Uint32ArrayPrototypeSlice,
    Float32ArrayPrototypeSlice,
    Float64ArrayPrototypeSlice,
    TypedArraySet,
    TypedArraySubarray,
    DataViewGet(DataViewElementKind),
    DataViewSet(DataViewElementKind),
    ArrayBufferPrototypeSlice,
    SetPrototypeForEach,
    MapConstructor(Rc<RefCell<Value>>),
    MapPrototypeSet,
    MapPrototypeGet,
    MapPrototypeHas,
    MapPrototypeDelete,
    MapPrototypeClear,
    MapPrototypeForEach,
    WeakMapConstructor(Rc<RefCell<Value>>),
    WeakMapPrototypeSet,
    WeakMapPrototypeGet,
    WeakMapPrototypeHas,
    WeakMapPrototypeDelete,
    ObjectConstructor,
    ObjectFreeze,
    ObjectIsFrozen,
    ObjectIsExtensible,
    ObjectSetPrototypeOf,
    ObjectDefineProperty,
    ObjectDefineProperties,
    ObjectGetOwnPropertyDescriptor,
    ObjectPrototypeHasOwnProperty,
    ObjectPrototypeIsPrototypeOf,
    ObjectPrototypePropertyIsEnumerable,
    PromiseConstructor,
}

pub struct NativeFunctionValue {
    name: String,
    properties: RefCell<HashMap<String, Value>>,
    frozen: std::cell::Cell<bool>,
    non_enumerable: RefCell<HashSet<String>>,
    object_prototype: RefCell<Option<Value>>,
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

#[derive(Clone, Debug)]
pub struct HostAccessorDescriptor {
    pub getter: Option<Value>,
    pub setter: Option<Value>,
    pub enumerable: bool,
    pub configurable: bool,
}

/// Opaque object provided by a trusted embedding application.
pub trait HostObject: std::fmt::Debug + std::any::Any {
    /// Provides a Rust-side type view for validating host-object arguments.
    fn as_any(&self) -> &dyn std::any::Any;

    /// Returns the concrete host type name for bounded diagnostics.
    fn host_type_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
    fn get(&self, property: &str) -> Result<Value, JsError>;
    fn set(&self, property: &str, value: Value) -> Result<(), JsError>;

    /// Deletes a configurable own property. Host objects are non-configurable by default.
    fn delete(&self, _property: &str) -> Result<bool, JsError> {
        Ok(false)
    }

    /// Checks property existence without confusing an absent property with
    /// an own property whose value is `undefined`.
    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(!matches!(self.get(property)?, Value::Undefined))
    }

    /// Returns an accessor descriptor for an own host property, if present.
    fn accessor_descriptor(
        &self,
        _property: &str,
    ) -> Result<Option<HostAccessorDescriptor>, JsError> {
        Ok(None)
    }

    /// Defines an accessor on a host object. False means unsupported.
    fn define_accessor(
        &self,
        _property: &str,
        _descriptor: HostAccessorDescriptor,
    ) -> Result<bool, JsError> {
        Ok(false)
    }

    /// Defines an own data property, including its enumerability.
    /// False means this host object does not support data descriptors.
    fn define_data_property(
        &self,
        _property: &str,
        _value: Value,
        _enumerable: bool,
    ) -> Result<bool, JsError> {
        Ok(false)
    }

    /// Returns own property names, or None when enumeration is unsupported.
    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        Ok(None)
    }

    /// Return values exposed by this object to array spread, if iterable.
    fn iterable_values(&self) -> Result<Option<Vec<Value>>, JsError> {
        Ok(None)
    }

    /// Returns the JavaScript prototype used for inherited property lookup.
    fn prototype(&self) -> Option<Value> {
        None
    }

    /// Changes the host object's internal prototype. False means unsupported.
    fn set_prototype(&self, _prototype: Option<Value>) -> Result<bool, JsError> {
        Ok(false)
    }
}

pub struct RegexHostObject {
    regex: Rc<Regex>,
    source: String,
    flags: String,
    global: bool,
    last_index: Rc<RefCell<Value>>,
    prototype: Option<Value>,
    array_prototype: Value,
}

impl std::fmt::Debug for RegexHostObject {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegexHostObject")
            .field("source", &self.source)
            .field("flags", &self.flags)
            .field("global", &self.global)
            .finish()
    }
}

impl HostObject for RegexHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        match property {
            "source" => Ok(Value::String(self.source.clone())),
            "flags" => Ok(Value::String(self.flags.clone())),
            "global" => Ok(Value::Boolean(self.global)),
            "lastIndex" => Ok(self.last_index.borrow().clone()),
            "ignoreCase" => Ok(Value::Boolean(self.flags.contains('i'))),
            "multiline" => Ok(Value::Boolean(self.flags.contains('m'))),
            "dotAll" => Ok(Value::Boolean(self.flags.contains('s'))),
            "test" => {
                let regex = self.regex.clone();
                let global = self.global;
                let last_index = self.last_index.clone();

                Ok(Value::native_function("test", move |arguments| {
                    let input = arguments
                        .first()
                        .map(Value::to_js_string)
                        .unwrap_or_else(|| "undefined".to_owned());

                    let start = if global {
                        let current = last_index.borrow().clone();
                        match regexp_match_start(&input, &current) {
                            Some(start) => start,
                            None => {
                                *last_index.borrow_mut() = Value::Number(0.0);
                                return Ok(Value::Boolean(false));
                            }
                        }
                    } else {
                        0
                    };

                    let matched = if global {
                        regex
                            .captures_from_pos(&input, start)
                            .map_err(regexp_execution_error)?
                    } else {
                        regex.captures(&input).map_err(regexp_execution_error)?
                    };

                    match matched {
                        Some(captures) => {
                            if global {
                                let end = captures
                                    .get(0)
                                    .map(|matched| matched.end())
                                    .unwrap_or(start);
                                *last_index.borrow_mut() = Value::Number(end as f64);
                            }
                            Ok(Value::Boolean(true))
                        }
                        None => {
                            if global {
                                *last_index.borrow_mut() = Value::Number(0.0);
                            }
                            Ok(Value::Boolean(false))
                        }
                    }
                }))
            }
            "exec" => {
                let regex = self.regex.clone();
                let global = self.global;
                let last_index = self.last_index.clone();
                let array_prototype = self.array_prototype.clone();

                Ok(Value::native_function("exec", move |arguments| {
                    let input = arguments
                        .first()
                        .map(Value::to_js_string)
                        .unwrap_or_else(|| "undefined".to_owned());

                    let start = if global {
                        let current = last_index.borrow().clone();
                        match regexp_match_start(&input, &current) {
                            Some(start) => start,
                            None => {
                                *last_index.borrow_mut() = Value::Number(0.0);
                                return Ok(Value::Null);
                            }
                        }
                    } else {
                        0
                    };

                    let captures = if global {
                        regex
                            .captures_from_pos(&input, start)
                            .map_err(regexp_execution_error)?
                    } else {
                        regex.captures(&input).map_err(regexp_execution_error)?
                    };

                    let Some(captures) = captures else {
                        if global {
                            *last_index.borrow_mut() = Value::Number(0.0);
                        }
                        return Ok(Value::Null);
                    };

                    let match_start = captures
                        .get(0)
                        .map(|matched| matched.start())
                        .unwrap_or(start);

                    if global {
                        let match_end = captures
                            .get(0)
                            .map(|matched| matched.end())
                            .unwrap_or(start);
                        *last_index.borrow_mut() = Value::Number(match_end as f64);
                    }

                    let mut elements = Vec::with_capacity(regex.captures_len());
                    for index in 0..regex.captures_len() {
                        elements.push(
                            captures
                                .get(index)
                                .map(|matched| Value::String(matched.as_str().to_owned()))
                                .unwrap_or(Value::Undefined),
                        );
                    }

                    let mut properties = HashMap::new();
                    properties.insert("index".to_owned(), Value::Number(match_start as f64));
                    properties.insert("input".to_owned(), Value::String(input));

                    Ok(Value::Array(Rc::new(ArrayValue {
                        elements: RefCell::new(elements),
                        properties: RefCell::new(properties),
                        holes: RefCell::new(HashSet::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        prototype: RefCell::new(Some(array_prototype.clone())),
                    })))
                }))
            }
            _ => Ok(Value::Undefined),
        }
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if property == "lastIndex" {
            *self.last_index.borrow_mut() = value;
            Ok(())
        } else {
            Err(JsError::Type("RegExp properties are read-only".into()))
        }
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.clone()
    }
}

#[derive(Debug)]
struct DateHostObject {
    timestamp_ms: Option<i64>,
}

impl HostObject for DateHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        match property {
            "getTime" | "valueOf" => {
                let timestamp = self.timestamp_ms;
                Ok(Value::native_function(property, move |_| {
                    Ok(Value::Number(
                        timestamp.map(|value| value as f64).unwrap_or(f64::NAN),
                    ))
                }))
            }
            "toISOString" => {
                let timestamp = self.timestamp_ms;
                Ok(Value::native_function("toISOString", move |_| {
                    let timestamp =
                        timestamp.ok_or_else(|| JsError::Type("Invalid time value".into()))?;
                    Ok(Value::String(date_to_iso_string(timestamp)))
                }))
            }
            "toJSON" => {
                let timestamp = self.timestamp_ms;
                Ok(Value::native_function("toJSON", move |_| match timestamp {
                    Some(timestamp) => Ok(Value::String(date_to_iso_string(timestamp))),
                    None => Ok(Value::Null),
                }))
            }
            _ => Ok(Value::Undefined),
        }
    }

    fn set(&self, property: &str, _value: Value) -> Result<(), JsError> {
        Err(JsError::Type(format!(
            "Date property '{property}' is read-only or unavailable"
        )))
    }
}

#[derive(Debug)]
struct ArrayBufferHostObject {
    bytes: Rc<RefCell<Vec<u8>>>,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl HostObject for ArrayBufferHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        if property == "byteLength" {
            return Ok(Value::Number(self.bytes.borrow().len() as f64));
        }

        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if property == "byteLength" {
            return Err(JsError::Type(
                "Cannot assign to read-only ArrayBuffer property 'byteLength'".into(),
            ));
        }

        let mut properties = self.properties.borrow_mut();
        if !properties.contains_key(property) && properties.len() >= 10_000 {
            return Err(JsError::LimitExceeded("ArrayBuffer properties"));
        }
        properties.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if property == "byteLength" {
            return Ok(false);
        }
        Ok(self.properties.borrow_mut().remove(property).is_some())
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(property == "byteLength" || self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let mut keys = self.properties.borrow().keys().cloned().collect::<Vec<_>>();
        if include_non_enumerable {
            keys.push("byteLength".to_owned());
        }
        Ok(Some(keys))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

#[derive(Debug)]
struct Uint8ArrayHostObject {
    bytes: Rc<RefCell<Vec<u8>>>,
    byte_offset: usize,
    length: usize,
    buffer: Value,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl HostObject for Uint8ArrayHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        match property {
            "length" => return Ok(Value::Number(self.length as f64)),
            "byteLength" => return Ok(Value::Number(self.length as f64)),
            "byteOffset" => return Ok(Value::Number(self.byte_offset as f64)),
            "buffer" => return Ok(self.buffer.clone()),
            _ => {}
        }

        if let Some(index) = array_index(property) {
            if index >= self.length {
                return Ok(Value::Undefined);
            }

            return Ok(self
                .bytes
                .borrow()
                .get(self.byte_offset + index)
                .map(|byte| Value::Number(*byte as f64))
                .unwrap_or(Value::Undefined));
        }

        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Err(JsError::Type(format!(
                "Cannot assign to read-only Uint8Array property '{property}'"
            )));
        }

        if let Some(index) = array_index(property) {
            if index < self.length {
                if let Some(byte) = self.bytes.borrow_mut().get_mut(self.byte_offset + index) {
                    *byte = to_uint8(&value);
                }
            }
            return Ok(());
        }

        let mut properties = self.properties.borrow_mut();
        if !properties.contains_key(property) && properties.len() >= 10_000 {
            return Err(JsError::LimitExceeded("typed array properties"));
        }
        properties.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Ok(false);
        }

        if let Some(index) = array_index(property) {
            return Ok(index >= self.length);
        }

        Ok(self.properties.borrow_mut().remove(property).is_some())
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Ok(true);
        }

        if let Some(index) = array_index(property) {
            return Ok(index < self.length);
        }

        Ok(self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let mut keys = (0..self.length)
            .map(|index| index.to_string())
            .collect::<Vec<_>>();
        keys.extend(self.properties.borrow().keys().cloned());
        Ok(Some(keys))
    }

    fn iterable_values(&self) -> Result<Option<Vec<Value>>, JsError> {
        let bytes = self.bytes.borrow();
        let start = self.byte_offset;
        let end = start + self.length;

        Ok(Some(
            bytes[start..end]
                .iter()
                .map(|byte| Value::Number(*byte as f64))
                .collect(),
        ))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

#[derive(Debug)]
struct Uint32ArrayHostObject {
    bytes: Rc<RefCell<Vec<u8>>>,
    byte_offset: usize,
    length: usize,
    buffer: Value,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl HostObject for Uint32ArrayHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        match property {
            "length" => return Ok(Value::Number(self.length as f64)),
            "byteLength" => return Ok(Value::Number((self.length * 4) as f64)),
            "byteOffset" => return Ok(Value::Number(self.byte_offset as f64)),
            "buffer" => return Ok(self.buffer.clone()),
            _ => {}
        }

        if let Some(index) = array_index(property) {
            if index >= self.length {
                return Ok(Value::Undefined);
            }

            let start = self.byte_offset + index * 4;
            let bytes = self.bytes.borrow();
            return Ok(bytes
                .get(start..start + 4)
                .map(|word| {
                    Value::Number(u32::from_ne_bytes([word[0], word[1], word[2], word[3]]) as f64)
                })
                .unwrap_or(Value::Undefined));
        }

        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Err(JsError::Type(format!(
                "Cannot assign to read-only Uint32Array property '{property}'"
            )));
        }

        if let Some(index) = array_index(property) {
            if index < self.length {
                let start = self.byte_offset + index * 4;
                if let Some(word) = self.bytes.borrow_mut().get_mut(start..start + 4) {
                    word.copy_from_slice(&to_uint32(&value).to_ne_bytes());
                }
            }
            return Ok(());
        }

        let mut properties = self.properties.borrow_mut();
        if !properties.contains_key(property) && properties.len() >= 10_000 {
            return Err(JsError::LimitExceeded("typed array properties"));
        }
        properties.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Ok(false);
        }

        if let Some(index) = array_index(property) {
            return Ok(index >= self.length);
        }

        Ok(self.properties.borrow_mut().remove(property).is_some())
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Ok(true);
        }

        if let Some(index) = array_index(property) {
            return Ok(index < self.length);
        }

        Ok(self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let mut keys = (0..self.length)
            .map(|index| index.to_string())
            .collect::<Vec<_>>();
        keys.extend(self.properties.borrow().keys().cloned());
        Ok(Some(keys))
    }

    fn iterable_values(&self) -> Result<Option<Vec<Value>>, JsError> {
        let bytes = self.bytes.borrow();
        let start = self.byte_offset;
        let end = start + self.length * 4;

        Ok(Some(
            bytes[start..end]
                .chunks_exact(4)
                .map(|word| {
                    Value::Number(u32::from_ne_bytes([word[0], word[1], word[2], word[3]]) as f64)
                })
                .collect(),
        ))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

#[derive(Debug)]
struct Float32ArrayHostObject {
    bytes: Rc<RefCell<Vec<u8>>>,
    byte_offset: usize,
    length: usize,
    buffer: Value,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl HostObject for Float32ArrayHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        match property {
            "length" => return Ok(Value::Number(self.length as f64)),
            "byteLength" => return Ok(Value::Number((self.length * 4) as f64)),
            "byteOffset" => return Ok(Value::Number(self.byte_offset as f64)),
            "buffer" => return Ok(self.buffer.clone()),
            _ => {}
        }

        if let Some(index) = array_index(property) {
            if index >= self.length {
                return Ok(Value::Undefined);
            }

            let start = self.byte_offset + index * 4;
            let bytes = self.bytes.borrow();
            return Ok(bytes
                .get(start..start + 4)
                .map(|word| {
                    Value::Number(f32::from_ne_bytes([word[0], word[1], word[2], word[3]]) as f64)
                })
                .unwrap_or(Value::Undefined));
        }

        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Err(JsError::Type(format!(
                "Cannot assign to read-only Float32Array property '{property}'"
            )));
        }

        if let Some(index) = array_index(property) {
            if index < self.length {
                let start = self.byte_offset + index * 4;
                if let Some(word) = self.bytes.borrow_mut().get_mut(start..start + 4) {
                    word.copy_from_slice(&(value.to_number() as f32).to_ne_bytes());
                }
            }
            return Ok(());
        }

        let mut properties = self.properties.borrow_mut();
        if !properties.contains_key(property) && properties.len() >= 10_000 {
            return Err(JsError::LimitExceeded("typed array properties"));
        }
        properties.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Ok(false);
        }

        if let Some(index) = array_index(property) {
            return Ok(index >= self.length);
        }

        Ok(self.properties.borrow_mut().remove(property).is_some())
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Ok(true);
        }

        if let Some(index) = array_index(property) {
            return Ok(index < self.length);
        }

        Ok(self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let mut keys = (0..self.length)
            .map(|index| index.to_string())
            .collect::<Vec<_>>();
        keys.extend(self.properties.borrow().keys().cloned());
        Ok(Some(keys))
    }

    fn iterable_values(&self) -> Result<Option<Vec<Value>>, JsError> {
        let bytes = self.bytes.borrow();
        let start = self.byte_offset;
        let end = start + self.length * 4;

        Ok(Some(
            bytes[start..end]
                .chunks_exact(4)
                .map(|word| {
                    Value::Number(f32::from_ne_bytes([word[0], word[1], word[2], word[3]]) as f64)
                })
                .collect(),
        ))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

#[derive(Debug)]
struct Float64ArrayHostObject {
    bytes: Rc<RefCell<Vec<u8>>>,
    byte_offset: usize,
    length: usize,
    buffer: Value,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl HostObject for Float64ArrayHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        match property {
            "length" => return Ok(Value::Number(self.length as f64)),
            "byteLength" => return Ok(Value::Number((self.length * 8) as f64)),
            "byteOffset" => return Ok(Value::Number(self.byte_offset as f64)),
            "buffer" => return Ok(self.buffer.clone()),
            _ => {}
        }

        if let Some(index) = array_index(property) {
            if index >= self.length {
                return Ok(Value::Undefined);
            }

            let start = self.byte_offset + index * 8;
            let bytes = self.bytes.borrow();
            return Ok(bytes
                .get(start..start + 8)
                .map(|word| {
                    Value::Number(f64::from_ne_bytes([
                        word[0], word[1], word[2], word[3], word[4], word[5], word[6], word[7],
                    ]))
                })
                .unwrap_or(Value::Undefined));
        }

        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Err(JsError::Type(format!(
                "Cannot assign to read-only Float64Array property '{property}'"
            )));
        }

        if let Some(index) = array_index(property) {
            if index < self.length {
                let start = self.byte_offset + index * 8;
                if let Some(word) = self.bytes.borrow_mut().get_mut(start..start + 8) {
                    word.copy_from_slice(&value.to_number().to_ne_bytes());
                }
            }
            return Ok(());
        }

        let mut properties = self.properties.borrow_mut();
        if !properties.contains_key(property) && properties.len() >= 10_000 {
            return Err(JsError::LimitExceeded("typed array properties"));
        }
        properties.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Ok(false);
        }

        if let Some(index) = array_index(property) {
            return Ok(index >= self.length);
        }

        Ok(self.properties.borrow_mut().remove(property).is_some())
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "length" | "byteLength" | "byteOffset" | "buffer") {
            return Ok(true);
        }

        if let Some(index) = array_index(property) {
            return Ok(index < self.length);
        }

        Ok(self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let mut keys = (0..self.length)
            .map(|index| index.to_string())
            .collect::<Vec<_>>();
        keys.extend(self.properties.borrow().keys().cloned());
        Ok(Some(keys))
    }

    fn iterable_values(&self) -> Result<Option<Vec<Value>>, JsError> {
        let bytes = self.bytes.borrow();
        let start = self.byte_offset;
        let end = start + self.length * 8;

        Ok(Some(
            bytes[start..end]
                .chunks_exact(8)
                .map(|word| {
                    Value::Number(f64::from_ne_bytes([
                        word[0], word[1], word[2], word[3], word[4], word[5], word[6], word[7],
                    ]))
                })
                .collect(),
        ))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

#[derive(Debug)]
struct DataViewHostObject {
    bytes: Rc<RefCell<Vec<u8>>>,
    byte_offset: usize,
    byte_length: usize,
    buffer: Value,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl HostObject for DataViewHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        match property {
            "byteLength" => return Ok(Value::Number(self.byte_length as f64)),
            "byteOffset" => return Ok(Value::Number(self.byte_offset as f64)),
            "buffer" => return Ok(self.buffer.clone()),
            _ => {}
        }

        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if matches!(property, "byteLength" | "byteOffset" | "buffer") {
            return Err(JsError::Type(format!(
                "Cannot assign to read-only DataView property '{property}'"
            )));
        }

        let mut properties = self.properties.borrow_mut();
        if !properties.contains_key(property) && properties.len() >= 10_000 {
            return Err(JsError::LimitExceeded("DataView properties"));
        }
        properties.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "byteLength" | "byteOffset" | "buffer") {
            return Ok(false);
        }
        Ok(self.properties.borrow_mut().remove(property).is_some())
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(matches!(property, "byteLength" | "byteOffset" | "buffer")
            || self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        let mut keys = self.properties.borrow().keys().cloned().collect::<Vec<_>>();
        if include_non_enumerable {
            keys.extend([
                "byteLength".to_owned(),
                "byteOffset".to_owned(),
                "buffer".to_owned(),
            ]);
        }
        Ok(Some(keys))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

#[derive(Debug)]
struct SetHostObject {
    values: RefCell<Vec<Value>>,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl SetHostObject {
    fn has(&self, value: &Value) -> bool {
        self.values
            .borrow()
            .iter()
            .any(|existing| set_values_equal(existing, value))
    }

    fn add(&self, value: Value) -> Result<(), JsError> {
        let mut values = self.values.borrow_mut();
        if values
            .iter()
            .any(|existing| set_values_equal(existing, &value))
        {
            return Ok(());
        }
        if values.len() >= MAX_ARRAY_LENGTH {
            return Err(JsError::LimitExceeded("Set size"));
        }
        values.push(value);
        Ok(())
    }

    fn delete_value(&self, value: &Value) -> bool {
        let mut values = self.values.borrow_mut();
        if let Some(index) = values
            .iter()
            .position(|existing| set_values_equal(existing, value))
        {
            values.remove(index);
            true
        } else {
            false
        }
    }

    fn clear_values(&self) {
        self.values.borrow_mut().clear();
    }
}

impl HostObject for SetHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        if property == "size" {
            return Ok(Value::Number(self.values.borrow().len() as f64));
        }
        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if property == "size" {
            return Err(JsError::Type("Set.size is read-only".into()));
        }
        let mut properties = self.properties.borrow_mut();
        if !properties.contains_key(property) && properties.len() >= 10_000 {
            return Err(JsError::LimitExceeded("Set properties"));
        }
        properties.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if property == "size" {
            return Ok(false);
        }
        self.properties.borrow_mut().remove(property);
        Ok(true)
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(property == "size" || self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        Ok(Some(self.properties.borrow().keys().cloned().collect()))
    }

    fn iterable_values(&self) -> Result<Option<Vec<Value>>, JsError> {
        Ok(Some(self.values.borrow().clone()))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

#[derive(Debug)]
struct MapHostObject {
    entries: RefCell<Vec<(Value, Value)>>,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl MapHostObject {
    fn index_of(&self, key: &Value) -> Option<usize> {
        self.entries
            .borrow()
            .iter()
            .position(|(existing, _)| set_values_equal(existing, key))
    }

    fn get_value(&self, key: &Value) -> Value {
        self.index_of(key)
            .and_then(|i| self.entries.borrow().get(i).map(|(_, v)| v.clone()))
            .unwrap_or(Value::Undefined)
    }

    fn has_value(&self, key: &Value) -> bool {
        self.index_of(key).is_some()
    }

    fn set_value(&self, key: Value, value: Value) -> Result<(), JsError> {
        if let Some(i) = self.index_of(&key) {
            self.entries.borrow_mut()[i].1 = value;
            return Ok(());
        }
        let mut entries = self.entries.borrow_mut();
        if entries.len() >= MAX_ARRAY_LENGTH {
            return Err(JsError::LimitExceeded("Map size"));
        }
        entries.push((key, value));
        Ok(())
    }

    fn delete_value(&self, key: &Value) -> bool {
        if let Some(i) = self.index_of(key) {
            self.entries.borrow_mut().remove(i);
            true
        } else {
            false
        }
    }

    fn clear_values(&self) {
        self.entries.borrow_mut().clear();
    }
}

impl HostObject for MapHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        if property == "size" {
            return Ok(Value::Number(self.entries.borrow().len() as f64));
        }
        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        if property == "size" {
            return Err(JsError::Type("Map.size is read-only".into()));
        }
        let mut props = self.properties.borrow_mut();
        if !props.contains_key(property) && props.len() >= 10_000 {
            return Err(JsError::LimitExceeded("Map properties"));
        }
        props.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if property == "size" {
            return Ok(false);
        }
        self.properties.borrow_mut().remove(property);
        Ok(true)
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(property == "size" || self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        Ok(Some(self.properties.borrow().keys().cloned().collect()))
    }

    fn iterable_values(&self) -> Result<Option<Vec<Value>>, JsError> {
        let entries = self.entries.borrow().clone();
        let mut result = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            result.push(Value::array(vec![key, value])?);
        }
        Ok(Some(result))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

#[derive(Debug)]
struct WeakMapHostObject {
    entries: RefCell<Vec<(Value, Value)>>,
    properties: RefCell<HashMap<String, Value>>,
    prototype: RefCell<Option<Value>>,
}

impl WeakMapHostObject {
    fn index_of(&self, key: &Value) -> Option<usize> {
        if !is_object_like(key) {
            return None;
        }
        self.entries
            .borrow()
            .iter()
            .position(|(existing, _)| existing == key)
    }

    fn get_value(&self, key: &Value) -> Value {
        self.index_of(key)
            .and_then(|i| self.entries.borrow().get(i).map(|(_, v)| v.clone()))
            .unwrap_or(Value::Undefined)
    }

    fn has_value(&self, key: &Value) -> bool {
        self.index_of(key).is_some()
    }

    fn set_value(&self, key: Value, value: Value) -> Result<(), JsError> {
        if !is_object_like(&key) {
            return Err(JsError::Type("Invalid value used as WeakMap key".into()));
        }
        if let Some(i) = self.index_of(&key) {
            self.entries.borrow_mut()[i].1 = value;
            return Ok(());
        }
        let mut entries = self.entries.borrow_mut();
        if entries.len() >= MAX_ARRAY_LENGTH {
            return Err(JsError::LimitExceeded("WeakMap size"));
        }
        entries.push((key, value));
        Ok(())
    }

    fn delete_value(&self, key: &Value) -> bool {
        if let Some(i) = self.index_of(key) {
            self.entries.borrow_mut().remove(i);
            true
        } else {
            false
        }
    }
}

impl HostObject for WeakMapHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        Ok(self
            .properties
            .borrow()
            .get(property)
            .cloned()
            .unwrap_or(Value::Undefined))
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        let mut props = self.properties.borrow_mut();
        if !props.contains_key(property) && props.len() >= 10_000 {
            return Err(JsError::LimitExceeded("WeakMap properties"));
        }
        props.insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        self.properties.borrow_mut().remove(property);
        Ok(true)
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(self.properties.borrow().contains_key(property))
    }

    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        Ok(Some(self.properties.borrow().keys().cloned().collect()))
    }

    fn prototype(&self) -> Option<Value> {
        self.prototype.borrow().clone()
    }

    fn set_prototype(&self, prototype: Option<Value>) -> Result<bool, JsError> {
        *self.prototype.borrow_mut() = prototype;
        Ok(true)
    }
}

fn collection_iterable_values(value: &Value, label: &str) -> Result<Vec<Value>, JsError> {
    match value {
        Value::Array(array) => Ok(array.elements.borrow().clone()),
        Value::String(string) => Ok(string
            .chars()
            .map(|c| Value::String(c.to_string()))
            .collect()),
        Value::HostObject(host) => host
            .iterable_values()?
            .ok_or_else(|| JsError::Type(format!("{label} argument is not iterable"))),
        other => Err(JsError::Type(format!(
            "{label} argument is not iterable: {}",
            other.to_js_string()
        ))),
    }
}

fn collection_entry(value: &Value, label: &str) -> Result<(Value, Value), JsError> {
    let pair = match value {
        Value::Array(array) => array.elements.borrow().clone(),
        Value::HostObject(host) => host
            .iterable_values()?
            .ok_or_else(|| JsError::Type(format!("{label} entry is not iterable")))?,
        other => {
            return Err(JsError::Type(format!(
                "{label} iterator value is not an entry object: {}",
                other.to_js_string()
            )));
        }
    };
    if pair.len() < 2 {
        return Err(JsError::Type(format!(
            "{label} iterator value does not contain a key/value pair"
        )));
    }
    Ok((pair[0].clone(), pair[1].clone()))
}

fn map_from_constructor_arguments(arguments: &[Value], prototype: Value) -> Result<Value, JsError> {
    let values = match arguments.first() {
        None | Some(Value::Null) | Some(Value::Undefined) => Vec::new(),
        Some(value) => collection_iterable_values(value, "Map")?,
    };
    if values.len() > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("Map size"));
    }

    let map = MapHostObject {
        entries: RefCell::new(Vec::new()),
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(Some(prototype)),
    };
    for entry in values {
        let (key, value) = collection_entry(&entry, "Map")?;
        map.set_value(key, value)?;
    }
    Ok(Value::HostObject(Rc::new(map)))
}

fn weak_map_from_constructor_arguments(
    arguments: &[Value],
    prototype: Value,
) -> Result<Value, JsError> {
    let values = match arguments.first() {
        None | Some(Value::Null) | Some(Value::Undefined) => Vec::new(),
        Some(value) => collection_iterable_values(value, "WeakMap")?,
    };
    if values.len() > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("WeakMap size"));
    }

    let map = WeakMapHostObject {
        entries: RefCell::new(Vec::new()),
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(Some(prototype)),
    };
    for entry in values {
        let (key, value) = collection_entry(&entry, "WeakMap")?;
        map.set_value(key, value)?;
    }
    Ok(Value::HostObject(Rc::new(map)))
}

fn set_values_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => (a.is_nan() && b.is_nan()) || a == b,
        _ => left == right,
    }
}

fn set_from_constructor_arguments(arguments: &[Value], prototype: Value) -> Result<Value, JsError> {
    let source_values = match arguments.first() {
        None | Some(Value::Null) | Some(Value::Undefined) => Vec::new(),
        Some(Value::Array(array)) => array.elements.borrow().clone(),
        Some(Value::String(string)) => string
            .chars()
            .map(|character| Value::String(character.to_string()))
            .collect(),
        Some(Value::HostObject(host)) => host
            .iterable_values()?
            .ok_or_else(|| JsError::Type("Set constructor argument is not iterable".into()))?,
        Some(other) => {
            return Err(JsError::Type(format!(
                "Set constructor argument is not iterable: {}",
                other.to_js_string()
            )));
        }
    };

    if source_values.len() > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("Set size"));
    }

    let set = SetHostObject {
        values: RefCell::new(Vec::new()),
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(Some(prototype)),
    };

    for value in source_values {
        set.add(value)?;
    }

    Ok(Value::HostObject(Rc::new(set)))
}

fn set_prototype_method(name: &str, kind: NativeFunctionKind, length: f64) -> Value {
    Value::NativeFunction(Rc::new(NativeFunctionValue {
        name: name.to_owned(),
        properties: RefCell::new(HashMap::from([(
            "length".to_owned(),
            Value::Number(length),
        )])),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::from(["length".to_owned()])),
        object_prototype: RefCell::new(None),
        kind,
    }))
}

fn to_uint8(value: &Value) -> u8 {
    let number = value.to_number();
    if !number.is_finite() || number == 0.0 {
        0
    } else {
        number.trunc().rem_euclid(256.0) as u8
    }
}

fn to_uint32(value: &Value) -> u32 {
    let number = value.to_number();
    if !number.is_finite() || number == 0.0 {
        0
    } else {
        number.trunc().rem_euclid(4_294_967_296.0) as u32
    }
}

fn typed_array_length(value: &Value) -> Result<usize, JsError> {
    let number = value.to_number();

    if number.is_nan() || number == 0.0 {
        return Ok(0);
    }

    if !number.is_finite() || number < 0.0 {
        return Err(JsError::Type("Invalid typed array length".into()));
    }

    let integer = number.trunc();
    if integer > MAX_ARRAY_LENGTH as f64 {
        return Err(JsError::LimitExceeded("typed array length"));
    }

    Ok(integer as usize)
}

fn new_array_buffer_host_value(bytes: Rc<RefCell<Vec<u8>>>, prototype: Option<Value>) -> Value {
    Value::HostObject(Rc::new(ArrayBufferHostObject {
        bytes,
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(prototype),
    }))
}

fn array_buffer_from_arguments(arguments: &[Value]) -> Result<Value, JsError> {
    let length = match arguments.first() {
        Some(value) => typed_array_length(value)?,
        None => 0,
    };

    let bytes = Rc::new(RefCell::new(vec![0; length]));
    Ok(new_array_buffer_host_value(bytes, None))
}

fn array_buffer_slice(
    buffer: &ArrayBufferHostObject,
    arguments: &[Value],
) -> Result<Value, JsError> {
    let bytes = buffer.bytes.borrow();
    let length = bytes.len();

    let start = arguments
        .first()
        .map(|value| typed_array_slice_index(value, length))
        .unwrap_or(0);

    let end = match arguments.get(1) {
        None | Some(Value::Undefined) => length,
        Some(value) => typed_array_slice_index(value, length),
    };

    let result = Rc::new(RefCell::new(bytes[start..end.max(start)].to_vec()));
    Ok(new_array_buffer_host_value(
        result,
        buffer.prototype.borrow().clone(),
    ))
}

fn uint8_array_from_arguments(
    arguments: &[Value],
    prototype: Rc<RefCell<Value>>,
    array_buffer_prototype: Option<Value>,
) -> Result<Value, JsError> {
    // The ArrayBuffer overload creates a view onto the existing bytes.
    if let Some(Value::HostObject(host)) = arguments.first() {
        if let Some(buffer) = host.as_any().downcast_ref::<ArrayBufferHostObject>() {
            let buffer_length = buffer.bytes.borrow().len();

            let byte_offset = match arguments.get(1) {
                None | Some(Value::Undefined) => 0,
                Some(value) => typed_array_length(value)?,
            };

            if byte_offset > buffer_length {
                return Err(JsError::Type(
                    "Uint8Array byteOffset is outside the ArrayBuffer".into(),
                ));
            }

            let length = match arguments.get(2) {
                None | Some(Value::Undefined) => buffer_length - byte_offset,
                Some(value) => typed_array_length(value)?,
            };

            if length > buffer_length - byte_offset {
                return Err(JsError::Type(
                    "Uint8Array view exceeds the ArrayBuffer bounds".into(),
                ));
            }

            return Ok(Value::HostObject(Rc::new(Uint8ArrayHostObject {
                bytes: buffer.bytes.clone(),
                byte_offset,
                length,
                buffer: arguments[0].clone(),
                properties: RefCell::new(HashMap::new()),
                prototype: RefCell::new(Some(prototype.borrow().clone())),
            })));
        }
    }

    // Numeric and array-like construction allocate a new backing buffer.
    let mut bytes = Vec::new();

    if let Some(source) = arguments.first() {
        let length = if is_object_like(source) {
            typed_array_length(&get_property(source, "length")?)?
        } else {
            typed_array_length(source)?
        };

        bytes.reserve(length);

        if is_object_like(source) {
            for index in 0..length {
                let value = get_property(source, &index.to_string())?;
                bytes.push(to_uint8(&value));
            }
        } else {
            bytes.resize(length, 0);
        }
    }

    let length = bytes.len();
    let bytes = Rc::new(RefCell::new(bytes));
    let buffer = new_array_buffer_host_value(bytes.clone(), array_buffer_prototype);

    Ok(Value::HostObject(Rc::new(Uint8ArrayHostObject {
        bytes,
        byte_offset: 0,
        length,
        buffer,
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(Some(prototype.borrow().clone())),
    })))
}

fn typed_array_slice_index(value: &Value, length: usize) -> usize {
    let number = value.to_number();

    if number.is_nan() || number == f64::NEG_INFINITY {
        return 0;
    }
    if number == f64::INFINITY {
        return length;
    }

    let integer = number.trunc();
    if integer < 0.0 {
        (length as f64 + integer).max(0.0) as usize
    } else {
        integer.min(length as f64) as usize
    }
}

fn uint8_array_slice(array: &Uint8ArrayHostObject, arguments: &[Value]) -> Result<Value, JsError> {
    let (result_bytes, buffer_prototype) = {
        let bytes = array.bytes.borrow();
        let start_index = array.byte_offset
            + arguments
                .first()
                .map(|value| typed_array_slice_index(value, array.length))
                .unwrap_or(0);

        let end_index = array.byte_offset
            + match arguments.get(1) {
                None | Some(Value::Undefined) => array.length,
                Some(value) => typed_array_slice_index(value, array.length),
            };

        let end_index = end_index.max(start_index);
        let result = bytes[start_index..end_index].to_vec();

        let buffer_prototype = match &array.buffer {
            Value::HostObject(host) => host
                .as_any()
                .downcast_ref::<ArrayBufferHostObject>()
                .and_then(|buffer| buffer.prototype.borrow().clone()),
            _ => None,
        };

        (result, buffer_prototype)
    };

    let length = result_bytes.len();
    let bytes = Rc::new(RefCell::new(result_bytes));
    let buffer = new_array_buffer_host_value(bytes.clone(), buffer_prototype);

    Ok(Value::HostObject(Rc::new(Uint8ArrayHostObject {
        bytes,
        byte_offset: 0,
        length,
        buffer,
        properties: RefCell::new(HashMap::new()),
        prototype: array.prototype.clone(),
    })))
}

fn uint32_array_from_arguments(
    arguments: &[Value],
    prototype: Value,
    array_buffer_prototype: Option<Value>,
) -> Result<Value, JsError> {
    // ArrayBuffer overload: construct a four-byte view over shared storage.
    if let Some(Value::HostObject(host)) = arguments.first() {
        if let Some(buffer) = host.as_any().downcast_ref::<ArrayBufferHostObject>() {
            let buffer_length = buffer.bytes.borrow().len();

            let byte_offset = match arguments.get(1) {
                None | Some(Value::Undefined) => 0,
                Some(value) => typed_array_length(value)?,
            };

            if byte_offset % 4 != 0 {
                return Err(JsError::Type(
                    "Uint32Array byteOffset must be aligned to 4 bytes".into(),
                ));
            }

            if byte_offset > buffer_length {
                return Err(JsError::Type(
                    "Uint32Array byteOffset is outside the ArrayBuffer".into(),
                ));
            }

            let remaining = buffer_length - byte_offset;
            let length = match arguments.get(2) {
                Some(value) if !matches!(value, Value::Undefined) => typed_array_length(value)?,
                _ => {
                    if remaining % 4 != 0 {
                        return Err(JsError::Type(
                            "ArrayBuffer length is not aligned for Uint32Array".into(),
                        ));
                    }
                    remaining / 4
                }
            };

            let byte_length = length
                .checked_mul(4)
                .ok_or(JsError::LimitExceeded("typed array length"))?;

            if byte_length > remaining {
                return Err(JsError::Type(
                    "Uint32Array view exceeds the ArrayBuffer bounds".into(),
                ));
            }

            return Ok(Value::HostObject(Rc::new(Uint32ArrayHostObject {
                bytes: buffer.bytes.clone(),
                byte_offset,
                length,
                buffer: arguments[0].clone(),
                properties: RefCell::new(HashMap::new()),
                prototype: RefCell::new(Some(prototype)),
            })));
        }
    }

    // Numeric and array-like construction allocate a new backing buffer.
    let mut bytes = Vec::new();

    if let Some(source) = arguments.first() {
        let length = if is_object_like(source) {
            typed_array_length(&get_property(source, "length")?)?
        } else {
            typed_array_length(source)?
        };

        let byte_length = length
            .checked_mul(4)
            .ok_or(JsError::LimitExceeded("typed array length"))?;
        bytes.reserve(byte_length);

        if is_object_like(source) {
            for index in 0..length {
                let value = get_property(source, &index.to_string())?;
                bytes.extend_from_slice(&to_uint32(&value).to_ne_bytes());
            }
        } else {
            bytes.resize(byte_length, 0);
        }
    }

    let length = bytes.len() / 4;
    let bytes = Rc::new(RefCell::new(bytes));
    let buffer = new_array_buffer_host_value(bytes.clone(), array_buffer_prototype);

    Ok(Value::HostObject(Rc::new(Uint32ArrayHostObject {
        bytes,
        byte_offset: 0,
        length,
        buffer,
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(Some(prototype)),
    })))
}

fn uint32_array_slice(
    array: &Uint32ArrayHostObject,
    arguments: &[Value],
) -> Result<Value, JsError> {
    let (result_bytes, buffer_prototype) = {
        let bytes = array.bytes.borrow();
        let start_element = arguments
            .first()
            .map(|value| typed_array_slice_index(value, array.length))
            .unwrap_or(0);

        let end_element = match arguments.get(1) {
            None | Some(Value::Undefined) => array.length,
            Some(value) => typed_array_slice_index(value, array.length),
        }
        .max(start_element);

        let start = array.byte_offset + start_element * 4;
        let end = array.byte_offset + end_element * 4;
        let result = bytes[start..end].to_vec();

        let buffer_prototype = match &array.buffer {
            Value::HostObject(host) => host
                .as_any()
                .downcast_ref::<ArrayBufferHostObject>()
                .and_then(|buffer| buffer.prototype.borrow().clone()),
            _ => None,
        };

        (result, buffer_prototype)
    };

    let length = result_bytes.len() / 4;
    let bytes = Rc::new(RefCell::new(result_bytes));
    let buffer = new_array_buffer_host_value(bytes.clone(), buffer_prototype);

    Ok(Value::HostObject(Rc::new(Uint32ArrayHostObject {
        bytes,
        byte_offset: 0,
        length,
        buffer,
        properties: RefCell::new(HashMap::new()),
        prototype: array.prototype.clone(),
    })))
}

fn float32_array_from_arguments(
    arguments: &[Value],
    prototype: Value,
    array_buffer_prototype: Option<Value>,
) -> Result<Value, JsError> {
    if let Some(Value::HostObject(host)) = arguments.first() {
        if let Some(buffer) = host.as_any().downcast_ref::<ArrayBufferHostObject>() {
            let buffer_length = buffer.bytes.borrow().len();

            let byte_offset = match arguments.get(1) {
                None | Some(Value::Undefined) => 0,
                Some(value) => typed_array_length(value)?,
            };

            if byte_offset % 4 != 0 {
                return Err(JsError::Type(
                    "Float32Array byteOffset must be aligned to 4 bytes".into(),
                ));
            }

            if byte_offset > buffer_length {
                return Err(JsError::Type(
                    "Float32Array byteOffset is outside the ArrayBuffer".into(),
                ));
            }

            let remaining = buffer_length - byte_offset;
            let length = match arguments.get(2) {
                Some(value) if !matches!(value, Value::Undefined) => typed_array_length(value)?,
                _ => {
                    if remaining % 4 != 0 {
                        return Err(JsError::Type(
                            "ArrayBuffer length is not aligned for Float32Array".into(),
                        ));
                    }
                    remaining / 4
                }
            };

            let byte_length = length
                .checked_mul(4)
                .ok_or(JsError::LimitExceeded("typed array length"))?;

            if byte_length > remaining {
                return Err(JsError::Type(
                    "Float32Array view exceeds the ArrayBuffer bounds".into(),
                ));
            }

            return Ok(Value::HostObject(Rc::new(Float32ArrayHostObject {
                bytes: buffer.bytes.clone(),
                byte_offset,
                length,
                buffer: arguments[0].clone(),
                properties: RefCell::new(HashMap::new()),
                prototype: RefCell::new(Some(prototype)),
            })));
        }
    }

    let mut bytes = Vec::new();

    if let Some(source) = arguments.first() {
        let length = if is_object_like(source) {
            typed_array_length(&get_property(source, "length")?)?
        } else {
            typed_array_length(source)?
        };

        let byte_length = length
            .checked_mul(4)
            .ok_or(JsError::LimitExceeded("typed array length"))?;
        bytes.reserve(byte_length);

        if is_object_like(source) {
            for index in 0..length {
                let value = get_property(source, &index.to_string())?;
                bytes.extend_from_slice(&(value.to_number() as f32).to_ne_bytes());
            }
        } else {
            bytes.resize(byte_length, 0);
        }
    }

    let length = bytes.len() / 4;
    let bytes = Rc::new(RefCell::new(bytes));
    let buffer = new_array_buffer_host_value(bytes.clone(), array_buffer_prototype);

    Ok(Value::HostObject(Rc::new(Float32ArrayHostObject {
        bytes,
        byte_offset: 0,
        length,
        buffer,
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(Some(prototype)),
    })))
}

fn float32_array_slice(
    array: &Float32ArrayHostObject,
    arguments: &[Value],
) -> Result<Value, JsError> {
    let (result_bytes, buffer_prototype) = {
        let bytes = array.bytes.borrow();
        let start_element = arguments
            .first()
            .map(|value| typed_array_slice_index(value, array.length))
            .unwrap_or(0);

        let end_element = match arguments.get(1) {
            None | Some(Value::Undefined) => array.length,
            Some(value) => typed_array_slice_index(value, array.length),
        }
        .max(start_element);

        let start = array.byte_offset + start_element * 4;
        let end = array.byte_offset + end_element * 4;
        let result = bytes[start..end].to_vec();

        let buffer_prototype = match &array.buffer {
            Value::HostObject(host) => host
                .as_any()
                .downcast_ref::<ArrayBufferHostObject>()
                .and_then(|buffer| buffer.prototype.borrow().clone()),
            _ => None,
        };

        (result, buffer_prototype)
    };

    let length = result_bytes.len() / 4;
    let bytes = Rc::new(RefCell::new(result_bytes));
    let buffer = new_array_buffer_host_value(bytes.clone(), buffer_prototype);

    Ok(Value::HostObject(Rc::new(Float32ArrayHostObject {
        bytes,
        byte_offset: 0,
        length,
        buffer,
        properties: RefCell::new(HashMap::new()),
        prototype: array.prototype.clone(),
    })))
}

fn float64_array_from_arguments(
    arguments: &[Value],
    prototype: Value,
    array_buffer_prototype: Option<Value>,
) -> Result<Value, JsError> {
    if let Some(Value::HostObject(host)) = arguments.first() {
        if let Some(buffer) = host.as_any().downcast_ref::<ArrayBufferHostObject>() {
            let buffer_length = buffer.bytes.borrow().len();

            let byte_offset = match arguments.get(1) {
                None | Some(Value::Undefined) => 0,
                Some(value) => typed_array_length(value)?,
            };

            if byte_offset % 8 != 0 {
                return Err(JsError::Type(
                    "Float64Array byteOffset must be aligned to 8 bytes".into(),
                ));
            }

            if byte_offset > buffer_length {
                return Err(JsError::Type(
                    "Float64Array byteOffset is outside the ArrayBuffer".into(),
                ));
            }

            let remaining = buffer_length - byte_offset;
            let length = match arguments.get(2) {
                Some(value) if !matches!(value, Value::Undefined) => typed_array_length(value)?,
                _ => {
                    if remaining % 8 != 0 {
                        return Err(JsError::Type(
                            "ArrayBuffer length is not aligned for Float64Array".into(),
                        ));
                    }
                    remaining / 8
                }
            };

            let byte_length = length
                .checked_mul(8)
                .ok_or(JsError::LimitExceeded("typed array length"))?;

            if byte_length > remaining {
                return Err(JsError::Type(
                    "Float64Array view exceeds the ArrayBuffer bounds".into(),
                ));
            }

            return Ok(Value::HostObject(Rc::new(Float64ArrayHostObject {
                bytes: buffer.bytes.clone(),
                byte_offset,
                length,
                buffer: arguments[0].clone(),
                properties: RefCell::new(HashMap::new()),
                prototype: RefCell::new(Some(prototype)),
            })));
        }
    }

    let mut bytes = Vec::new();

    if let Some(source) = arguments.first() {
        let length = if is_object_like(source) {
            typed_array_length(&get_property(source, "length")?)?
        } else {
            typed_array_length(source)?
        };

        let byte_length = length
            .checked_mul(8)
            .ok_or(JsError::LimitExceeded("typed array length"))?;
        bytes.reserve(byte_length);

        if is_object_like(source) {
            for index in 0..length {
                let value = get_property(source, &index.to_string())?;
                bytes.extend_from_slice(&value.to_number().to_ne_bytes());
            }
        } else {
            bytes.resize(byte_length, 0);
        }
    }

    let length = bytes.len() / 8;
    let bytes = Rc::new(RefCell::new(bytes));
    let buffer = new_array_buffer_host_value(bytes.clone(), array_buffer_prototype);

    Ok(Value::HostObject(Rc::new(Float64ArrayHostObject {
        bytes,
        byte_offset: 0,
        length,
        buffer,
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(Some(prototype)),
    })))
}

fn float64_array_slice(
    array: &Float64ArrayHostObject,
    arguments: &[Value],
) -> Result<Value, JsError> {
    let (result_bytes, buffer_prototype) = {
        let bytes = array.bytes.borrow();
        let start_element = arguments
            .first()
            .map(|value| typed_array_slice_index(value, array.length))
            .unwrap_or(0);

        let end_element = match arguments.get(1) {
            None | Some(Value::Undefined) => array.length,
            Some(value) => typed_array_slice_index(value, array.length),
        }
        .max(start_element);

        let start = array.byte_offset + start_element * 8;
        let end = array.byte_offset + end_element * 8;
        let result = bytes[start..end].to_vec();

        let buffer_prototype = match &array.buffer {
            Value::HostObject(host) => host
                .as_any()
                .downcast_ref::<ArrayBufferHostObject>()
                .and_then(|buffer| buffer.prototype.borrow().clone()),
            _ => None,
        };

        (result, buffer_prototype)
    };

    let length = result_bytes.len() / 8;
    let bytes = Rc::new(RefCell::new(result_bytes));
    let buffer = new_array_buffer_host_value(bytes.clone(), buffer_prototype);

    Ok(Value::HostObject(Rc::new(Float64ArrayHostObject {
        bytes,
        byte_offset: 0,
        length,
        buffer,
        properties: RefCell::new(HashMap::new()),
        prototype: array.prototype.clone(),
    })))
}

fn data_view_to_index(value: Option<&Value>) -> Result<usize, JsError> {
    let Some(value) = value else {
        return Ok(0);
    };

    let number = value.to_number();
    if number.is_nan() || number == 0.0 {
        return Ok(0);
    }
    if !number.is_finite() {
        return Err(JsError::Type("Invalid DataView index".into()));
    }

    let integer = number.trunc();
    if integer < 0.0 {
        return Err(JsError::Type("Invalid DataView index".into()));
    }
    if integer > MAX_ARRAY_LENGTH as f64 {
        return Err(JsError::LimitExceeded("DataView index"));
    }

    Ok(integer as usize)
}

fn data_view_from_arguments(arguments: &[Value]) -> Result<Value, JsError> {
    let buffer_value = arguments
        .first()
        .ok_or_else(|| JsError::Type("DataView requires an ArrayBuffer".into()))?;

    let Value::HostObject(host) = buffer_value else {
        return Err(JsError::Type("DataView requires an ArrayBuffer".into()));
    };

    let buffer = host
        .as_any()
        .downcast_ref::<ArrayBufferHostObject>()
        .ok_or_else(|| JsError::Type("DataView requires an ArrayBuffer".into()))?;

    let buffer_length = buffer.bytes.borrow().len();
    let byte_offset = data_view_to_index(arguments.get(1))?;

    if byte_offset > buffer_length {
        return Err(JsError::Type(
            "DataView byteOffset is outside the ArrayBuffer".into(),
        ));
    }

    let remaining = buffer_length - byte_offset;
    let byte_length = match arguments.get(2) {
        Some(value) if !matches!(value, Value::Undefined) => data_view_to_index(Some(value))?,
        _ => remaining,
    };

    if byte_length > remaining {
        return Err(JsError::Type(
            "DataView view exceeds the ArrayBuffer bounds".into(),
        ));
    }

    Ok(Value::HostObject(Rc::new(DataViewHostObject {
        bytes: buffer.bytes.clone(),
        byte_offset,
        byte_length,
        buffer: buffer_value.clone(),
        properties: RefCell::new(HashMap::new()),
        prototype: RefCell::new(None),
    })))
}

fn data_view_element_size(kind: DataViewElementKind) -> usize {
    match kind {
        DataViewElementKind::Int8 | DataViewElementKind::Uint8 => 1,
        DataViewElementKind::Int16 | DataViewElementKind::Uint16 => 2,
        DataViewElementKind::Int32 | DataViewElementKind::Uint32 | DataViewElementKind::Float32 => {
            4
        }
        DataViewElementKind::Float64 => 8,
    }
}

fn data_view_get(
    view: &DataViewHostObject,
    kind: DataViewElementKind,
    arguments: &[Value],
) -> Result<Value, JsError> {
    let offset = data_view_to_index(arguments.first())?;
    let size = data_view_element_size(kind);
    let end = offset
        .checked_add(size)
        .filter(|end| *end <= view.byte_length)
        .ok_or_else(|| JsError::Type("DataView read is outside the view bounds".into()))?;

    let little_endian = arguments.get(1).is_some_and(Value::is_truthy);
    let start = view.byte_offset + offset;
    let bytes = view.bytes.borrow();
    let data = &bytes[start..view.byte_offset + end];

    let value = match kind {
        DataViewElementKind::Int8 => data[0] as i8 as f64,
        DataViewElementKind::Uint8 => data[0] as f64,
        DataViewElementKind::Int16 => {
            let word = [data[0], data[1]];
            if little_endian {
                i16::from_le_bytes(word) as f64
            } else {
                i16::from_be_bytes(word) as f64
            }
        }
        DataViewElementKind::Uint16 => {
            let word = [data[0], data[1]];
            if little_endian {
                u16::from_le_bytes(word) as f64
            } else {
                u16::from_be_bytes(word) as f64
            }
        }
        DataViewElementKind::Int32 => {
            let word = [data[0], data[1], data[2], data[3]];
            if little_endian {
                i32::from_le_bytes(word) as f64
            } else {
                i32::from_be_bytes(word) as f64
            }
        }
        DataViewElementKind::Uint32 => {
            let word = [data[0], data[1], data[2], data[3]];
            if little_endian {
                u32::from_le_bytes(word) as f64
            } else {
                u32::from_be_bytes(word) as f64
            }
        }
        DataViewElementKind::Float32 => {
            let word = [data[0], data[1], data[2], data[3]];
            if little_endian {
                f32::from_le_bytes(word) as f64
            } else {
                f32::from_be_bytes(word) as f64
            }
        }
        DataViewElementKind::Float64 => {
            let word = [
                data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
            ];
            if little_endian {
                f64::from_le_bytes(word)
            } else {
                f64::from_be_bytes(word)
            }
        }
    };

    Ok(Value::Number(value))
}

fn data_view_set(
    view: &DataViewHostObject,
    kind: DataViewElementKind,
    arguments: &[Value],
) -> Result<Value, JsError> {
    let offset = data_view_to_index(arguments.first())?;
    let size = data_view_element_size(kind);
    let end = offset
        .checked_add(size)
        .filter(|end| *end <= view.byte_length)
        .ok_or_else(|| JsError::Type("DataView write is outside the view bounds".into()))?;

    let value = arguments.get(1).unwrap_or(&Value::Undefined);
    let number = value.to_number();
    let little_endian = arguments.get(2).is_some_and(Value::is_truthy);

    let encoded = match kind {
        DataViewElementKind::Int8 | DataViewElementKind::Uint8 => {
            vec![to_uint8(value)]
        }
        DataViewElementKind::Int16 | DataViewElementKind::Uint16 => {
            let word = to_uint32(value) as u16;
            if little_endian {
                word.to_le_bytes().to_vec()
            } else {
                word.to_be_bytes().to_vec()
            }
        }
        DataViewElementKind::Int32 | DataViewElementKind::Uint32 => {
            let word = to_uint32(value);
            if little_endian {
                word.to_le_bytes().to_vec()
            } else {
                word.to_be_bytes().to_vec()
            }
        }
        DataViewElementKind::Float32 => {
            let word = number as f32;
            if little_endian {
                word.to_le_bytes().to_vec()
            } else {
                word.to_be_bytes().to_vec()
            }
        }
        DataViewElementKind::Float64 => {
            if little_endian {
                number.to_le_bytes().to_vec()
            } else {
                number.to_be_bytes().to_vec()
            }
        }
    };

    let start = view.byte_offset + offset;
    view.bytes.borrow_mut()[start..view.byte_offset + end].copy_from_slice(&encoded);
    Ok(Value::Undefined)
}

fn data_view_prototype_method(name: &str, kind: NativeFunctionKind) -> Value {
    Value::NativeFunction(Rc::new(NativeFunctionValue {
        name: name.to_owned(),
        properties: RefCell::new(HashMap::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        kind,
        object_prototype: RefCell::new(None),
    }))
}

#[derive(Clone, Copy, Debug)]
enum TypedArrayElementKind {
    Uint8,
    Uint32,
    Float32,
    Float64,
}

struct TypedArrayInfo {
    bytes: Rc<RefCell<Vec<u8>>>,
    byte_offset: usize,
    length: usize,
    buffer: Value,
    prototype: Option<Value>,
    kind: TypedArrayElementKind,
}

impl TypedArrayInfo {
    fn element_size(&self) -> usize {
        match self.kind {
            TypedArrayElementKind::Uint8 => 1,
            TypedArrayElementKind::Uint32 | TypedArrayElementKind::Float32 => 4,
            TypedArrayElementKind::Float64 => 8,
        }
    }
}

fn typed_array_info(value: &Value) -> Result<TypedArrayInfo, JsError> {
    let Value::HostObject(host) = value else {
        return Err(JsError::Type(
            "TypedArray method called on incompatible receiver".into(),
        ));
    };

    if let Some(array) = host.as_any().downcast_ref::<Uint8ArrayHostObject>() {
        return Ok(TypedArrayInfo {
            bytes: array.bytes.clone(),
            byte_offset: array.byte_offset,
            length: array.length,
            buffer: array.buffer.clone(),
            prototype: array.prototype.borrow().clone(),
            kind: TypedArrayElementKind::Uint8,
        });
    }

    if let Some(array) = host.as_any().downcast_ref::<Uint32ArrayHostObject>() {
        return Ok(TypedArrayInfo {
            bytes: array.bytes.clone(),
            byte_offset: array.byte_offset,
            length: array.length,
            buffer: array.buffer.clone(),
            prototype: array.prototype.borrow().clone(),
            kind: TypedArrayElementKind::Uint32,
        });
    }

    if let Some(array) = host.as_any().downcast_ref::<Float32ArrayHostObject>() {
        return Ok(TypedArrayInfo {
            bytes: array.bytes.clone(),
            byte_offset: array.byte_offset,
            length: array.length,
            buffer: array.buffer.clone(),
            prototype: array.prototype.borrow().clone(),
            kind: TypedArrayElementKind::Float32,
        });
    }

    if let Some(array) = host.as_any().downcast_ref::<Float64ArrayHostObject>() {
        return Ok(TypedArrayInfo {
            bytes: array.bytes.clone(),
            byte_offset: array.byte_offset,
            length: array.length,
            buffer: array.buffer.clone(),
            prototype: array.prototype.borrow().clone(),
            kind: TypedArrayElementKind::Float64,
        });
    }

    Err(JsError::Type(
        "TypedArray method called on incompatible receiver".into(),
    ))
}

fn typed_array_prototype_method(name: &str, kind: NativeFunctionKind) -> Value {
    Value::NativeFunction(Rc::new(NativeFunctionValue {
        name: name.to_owned(),
        properties: RefCell::new(HashMap::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        kind,
        object_prototype: RefCell::new(None),
    }))
}

fn typed_array_source_values(source: &Value) -> Result<Vec<Value>, JsError> {
    if let Value::Array(array) = source {
        return Ok(array.elements.borrow().clone());
    }

    if let Value::HostObject(host) = source {
        if let Some(values) = host.iterable_values()? {
            if values.len() > MAX_ARRAY_LENGTH {
                return Err(JsError::LimitExceeded("typed array source length"));
            }
            return Ok(values);
        }
    }

    if !is_object_like(source) && !matches!(source, Value::String(_)) {
        return Err(JsError::Type(
            "TypedArray.set source must be an object".into(),
        ));
    }

    let length = typed_array_length(&get_property(source, "length")?)?;
    let mut values = Vec::with_capacity(length);

    for index in 0..length {
        values.push(get_property(source, &index.to_string())?);
    }

    Ok(values)
}

fn typed_array_set(target: &TypedArrayInfo, arguments: &[Value]) -> Result<Value, JsError> {
    let source = arguments
        .first()
        .ok_or_else(|| JsError::Type("TypedArray.set requires a source".into()))?;

    // Read every source value before mutating the destination. This also makes
    // overlapping views behave correctly.
    let values = typed_array_source_values(source)?;
    let offset = match arguments.get(1) {
        None | Some(Value::Undefined) => 0,
        Some(value) => typed_array_length(value)?,
    };

    let end = offset
        .checked_add(values.len())
        .filter(|end| *end <= target.length)
        .ok_or_else(|| JsError::Type("TypedArray.set source exceeds destination bounds".into()))?;

    let element_size = target.element_size();
    let mut bytes = target.bytes.borrow_mut();

    for (index, value) in values.iter().enumerate() {
        let start = target.byte_offset + (offset + index) * element_size;
        let destination = &mut bytes[start..start + element_size];

        match target.kind {
            TypedArrayElementKind::Uint8 => {
                destination[0] = to_uint8(value);
            }
            TypedArrayElementKind::Uint32 => {
                destination.copy_from_slice(&to_uint32(value).to_ne_bytes());
            }
            TypedArrayElementKind::Float32 => {
                destination.copy_from_slice(&(value.to_number() as f32).to_ne_bytes());
            }
            TypedArrayElementKind::Float64 => {
                destination.copy_from_slice(&value.to_number().to_ne_bytes());
            }
        }
    }

    debug_assert_eq!(end, offset + values.len());
    Ok(Value::Undefined)
}

fn typed_array_subarray(target: &TypedArrayInfo, arguments: &[Value]) -> Result<Value, JsError> {
    let begin = arguments
        .first()
        .map(|value| typed_array_slice_index(value, target.length))
        .unwrap_or(0);

    let end = match arguments.get(1) {
        None | Some(Value::Undefined) => target.length,
        Some(value) => typed_array_slice_index(value, target.length),
    }
    .max(begin);

    let length = end - begin;
    let byte_offset = target.byte_offset + begin * target.element_size();
    let prototype = target.prototype.clone();
    let buffer = target.buffer.clone();
    let bytes = target.bytes.clone();

    let view = match target.kind {
        TypedArrayElementKind::Uint8 => Value::HostObject(Rc::new(Uint8ArrayHostObject {
            bytes,
            byte_offset,
            length,
            buffer,
            properties: RefCell::new(HashMap::new()),
            prototype: RefCell::new(prototype),
        })),
        TypedArrayElementKind::Uint32 => Value::HostObject(Rc::new(Uint32ArrayHostObject {
            bytes,
            byte_offset,
            length,
            buffer,
            properties: RefCell::new(HashMap::new()),
            prototype: RefCell::new(prototype),
        })),
        TypedArrayElementKind::Float32 => Value::HostObject(Rc::new(Float32ArrayHostObject {
            bytes,
            byte_offset,
            length,
            buffer,
            properties: RefCell::new(HashMap::new()),
            prototype: RefCell::new(prototype),
        })),
        TypedArrayElementKind::Float64 => Value::HostObject(Rc::new(Float64ArrayHostObject {
            bytes,
            byte_offset,
            length,
            buffer,
            properties: RefCell::new(HashMap::new()),
            prototype: RefCell::new(prototype),
        })),
    };

    Ok(view)
}

fn current_time_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
        Err(error) => {
            let millis = error.duration().as_millis().min(i64::MAX as u128) as i64;
            -millis
        }
    }
}

fn date_time_clip(value: f64) -> Option<i64> {
    const MAX_TIME_CLIP: f64 = 8_640_000_000_000_000.0;

    if !value.is_finite() || value.abs() > MAX_TIME_CLIP {
        return None;
    }

    Some(value.trunc() as i64)
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };

    if month <= 2 {
        year += 1;
    }

    (year, month as u32, day as u32)
}

fn date_to_iso_string(timestamp_ms: i64) -> String {
    const MILLIS_PER_DAY: i64 = 86_400_000;

    let days = timestamp_ms.div_euclid(MILLIS_PER_DAY);
    let day_millis = timestamp_ms.rem_euclid(MILLIS_PER_DAY);
    let (year, month, day) = civil_from_days(days);

    let hour = day_millis / 3_600_000;
    let minute = (day_millis % 3_600_000) / 60_000;
    let second = (day_millis % 60_000) / 1_000;
    let millisecond = day_millis % 1_000;

    let year_text = if (0..=9_999).contains(&year) {
        format!("{year:04}")
    } else if year < 0 {
        format!("-{:06}", -year)
    } else {
        format!("+{year:06}")
    };

    format!("{year_text}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millisecond:03}Z")
}

fn array_join(
    receiver: &Value,
    arguments: &[Value],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    if matches!(receiver, Value::Undefined | Value::Null) {
        return Err(JsError::Type(
            "Array.prototype.join called on null or undefined".into(),
        ));
    }

    let separator = match arguments.first() {
        None | Some(Value::Undefined) => ",".to_owned(),
        Some(value) => value.to_js_string(),
    };

    // Read length exactly once, as required for array-like receivers.
    let length_value = runtime.get_property_with_receiver(receiver, "length", receiver, budget)?;
    let length = regexp_to_length(&length_value);

    if length > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("Array.join length"));
    }

    let mut output = String::new();

    for index in 0..length {
        if index != 0 {
            output.push_str(&separator);
        }

        let property = index.to_string();
        let value = runtime.get_property_with_receiver(receiver, &property, receiver, budget)?;

        // Null and undefined elements contribute empty fields.
        if !matches!(value, Value::Null | Value::Undefined) {
            output.push_str(&value.to_js_string());
        }

        if output.len() > MAX_ARRAY_JOIN_OUTPUT_BYTES {
            return Err(JsError::LimitExceeded("Array.join output size"));
        }
    }

    Ok(Value::String(output))
}

fn array_includes(
    receiver: &Value,
    arguments: &[Value],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    if matches!(receiver, Value::Undefined | Value::Null) {
        return Err(JsError::Type(
            "Array.prototype.includes called on null or undefined".into(),
        ));
    }

    let needle = arguments.first().cloned().unwrap_or(Value::Undefined);
    let length_value = runtime.get_property_with_receiver(receiver, "length", receiver, budget)?;
    let length = regexp_to_length(&length_value);

    if length > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("Array.includes length"));
    }

    let from_index = arguments.get(1).map(to_integer_or_infinity).unwrap_or(0.0);

    let start = if from_index < 0.0 {
        (length as f64 + from_index).max(0.0) as usize
    } else {
        from_index.min(length as f64) as usize
    };

    for index in start..length {
        let property = index.to_string();
        let value = runtime.get_property_with_receiver(receiver, &property, receiver, budget)?;

        let matches = match (&value, &needle) {
            (Value::Number(left), Value::Number(right)) => {
                left == right || (left.is_nan() && right.is_nan())
            }
            _ => value == needle,
        };

        if matches {
            return Ok(Value::Boolean(true));
        }
    }

    Ok(Value::Boolean(false))
}

fn regexp_to_length(value: &Value) -> usize {
    let number = value.to_number();

    if number.is_nan() || number <= 0.0 {
        0
    } else if !number.is_finite() || number >= usize::MAX as f64 {
        usize::MAX
    } else {
        number.floor() as usize
    }
}

fn regexp_match_start(input: &str, last_index: &Value) -> Option<usize> {
    let mut start = regexp_to_length(last_index);

    if start > input.len() {
        return None;
    }

    // regex-lite uses UTF-8 byte offsets. Move an offset inside a code point
    // forward to the next valid boundary rather than risking a slicing panic.
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }

    Some(start)
}

fn regexp_execution_error(error: fancy_regex::Error) -> JsError {
    JsError::Type(format!("Regular expression execution failed: {error}"))
}

fn regex_quantifier_body_is_valid(body: &[char]) -> bool {
    if body.is_empty() {
        return false;
    }

    let commas: Vec<usize> = body
        .iter()
        .enumerate()
        .filter_map(|(index, ch)| (*ch == ',').then_some(index))
        .collect();

    let is_digits = |digits: &[char]| !digits.is_empty() && digits.iter().all(char::is_ascii_digit);

    match commas.as_slice() {
        [] => is_digits(body),
        [comma] => {
            is_digits(&body[..*comma]) && body[*comma + 1..].iter().all(char::is_ascii_digit)
        }
        _ => false,
    }
}

fn regex_quantifier_close(chars: &[char], open: usize) -> Option<usize> {
    let mut index = open + 1;

    while index < chars.len() {
        match chars[index] {
            '\\' => index += 2,
            '}' => return Some(index),
            _ => index += 1,
        }
    }

    None
}

// ECMAScript's non-Unicode regex grammar permits literal braces when
// they do not form a valid decimal quantifier. regex-lite requires
// those literal braces to be escaped.
fn normalize_legacy_regex_braces(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut quantifier_braces = vec![false; chars.len()];
    let mut in_class = false;
    let mut class_first = false;
    let mut index = 0;

    // Identify valid {m}, {m,}, and {m,n} quantifiers outside classes.
    while index < chars.len() {
        let ch = chars[index];

        if ch == '\\' {
            index += 2;
            continue;
        }

        if in_class {
            if class_first && ch == '^' {
                index += 1;
                continue;
            }

            if class_first && ch == ']' {
                class_first = false;
                index += 1;
                continue;
            }

            if ch == ']' {
                in_class = false;
            } else {
                class_first = false;
            }

            index += 1;
            continue;
        }

        match ch {
            '[' => {
                in_class = true;
                class_first = true;
            }
            '{' => {
                if let Some(close) = regex_quantifier_close(&chars, index) {
                    if regex_quantifier_body_is_valid(&chars[index + 1..close]) {
                        quantifier_braces[index] = true;
                        quantifier_braces[close] = true;
                    }
                }
            }
            _ => {}
        }

        index += 1;
    }

    // Escape only braces that are not part of a valid quantifier.
    let mut output = String::with_capacity(pattern.len() + 8);
    in_class = false;
    class_first = false;
    let mut escaped = false;

    for (index, ch) in chars.iter().copied().enumerate() {
        if escaped {
            output.push(ch);
            escaped = false;
            if in_class {
                class_first = false;
            }
            continue;
        }

        if ch == '\\' {
            output.push(ch);
            escaped = true;
            continue;
        }

        if in_class {
            // Legacy ECMAScript permits an unescaped '[' inside a class
            // as a literal; fancy-regex requires it to be escaped.
            if ch == '[' {
                output.push('\\');
            }
            output.push(ch);

            if class_first && ch == '^' {
                continue;
            }

            if class_first && ch == ']' {
                class_first = false;
                continue;
            }

            if ch == ']' {
                in_class = false;
            } else {
                class_first = false;
            }

            continue;
        }

        if ch == '[' {
            in_class = true;
            class_first = true;
            output.push(ch);
            continue;
        }

        if matches!(ch, '{' | '}') && !quantifier_braces[index] {
            output.push('\\');
        }

        output.push(ch);
    }

    output
}

fn make_regexp_value(pattern: &str, flags: &str, array_prototype: Value) -> Result<Value, JsError> {
    make_regexp_value_with_prototype(pattern, flags, None, array_prototype)
}

fn make_regexp_value_with_prototype(
    pattern: &str,
    flags: &str,
    prototype: Option<Value>,
    array_prototype: Value,
) -> Result<Value, JsError> {
    const MAX_REGEX_PATTERN_BYTES: usize = 64 * 1024;

    if pattern.len() > MAX_REGEX_PATTERN_BYTES {
        return Err(JsError::LimitExceeded("regular expression pattern size"));
    }

    let mut seen = HashSet::new();
    let mut case_insensitive = false;
    let mut multi_line = false;
    let mut dot_matches_new_line = false;
    let mut global = false;

    for flag in flags.chars() {
        if !seen.insert(flag) {
            return Err(JsError::Syntax(format!(
                "Duplicate regular expression flag: {flag}"
            )));
        }

        match flag {
            'g' => global = true,
            'i' => case_insensitive = true,
            'm' => multi_line = true,
            's' => dot_matches_new_line = true,
            _ => {
                return Err(JsError::Syntax(format!(
                    "Unsupported regular expression flag: {flag}"
                )));
            }
        }
    }

    let normalized_pattern = normalize_legacy_regex_braces(pattern);
    let mut builder = RegexBuilder::new(&normalized_pattern);
    builder.case_insensitive(case_insensitive);
    builder.multi_line(multi_line);
    builder.dot_matches_new_line(dot_matches_new_line);
    builder.backtrack_limit(1_000_000);

    let regex = builder.build().map_err(|error| {
        let mut chars = pattern.chars();
        let preview: String = chars.by_ref().take(240).collect();
        let truncated = chars.next().is_some();
        JsError::Syntax(format!(
            "Invalid regular expression pattern {preview:?}{} with flags {flags:?}: {error}",
            if truncated { " (truncated)" } else { "" }
        ))
    })?;

    Ok(Value::HostObject(Rc::new(RegexHostObject {
        regex: Rc::new(regex),
        source: pattern.to_owned(),
        flags: flags.to_owned(),
        global,
        last_index: Rc::new(RefCell::new(Value::Number(0.0))),
        prototype,
        array_prototype,
    })))
}

#[cfg(test)]
mod legacy_regex_brace_compatibility_tests {
    use super::*;

    #[test]
    fn css_custom_property_pattern_accepts_literal_braces() {
        let pattern = r"(?:^[^;\-\s}]+)?--[^;{}]*?:[^{};]*?{[^}]*?}(?:[;\n]|$)?";

        let normalized = normalize_legacy_regex_braces(pattern);
        let regex = Regex::new(&normalized).unwrap();

        assert!(regex.is_match("--theme: {color: red}").unwrap());
        assert!(regex.is_match("--theme: {color: red}\n").unwrap());
    }

    #[test]
    fn valid_decimal_quantifiers_are_preserved() {
        for pattern in ["a{2}", "a{2,3}", "a{2,}"] {
            let normalized = normalize_legacy_regex_braces(pattern);
            assert_eq!(normalized, pattern);
            assert!(Regex::new(&normalized).is_ok());
        }

        assert!(
            Regex::new(&normalize_legacy_regex_braces("a{2,3}"))
                .unwrap()
                .is_match("aaa")
                .unwrap()
        );
    }

    #[test]
    fn braces_inside_character_classes_are_unchanged() {
        let pattern = r"[{}]+";
        assert_eq!(normalize_legacy_regex_braces(pattern), pattern);

        let regex = Regex::new(pattern).unwrap();
        assert!(regex.is_match("{}").unwrap());
    }

    #[test]
    fn already_escaped_braces_remain_unchanged() {
        let pattern = r"\{literal\}";
        assert_eq!(normalize_legacy_regex_braces(pattern), pattern);
        assert!(Regex::new(pattern).unwrap().is_match("{literal}").unwrap());
    }
}

#[cfg(test)]
mod fancy_regex_compatibility_tests {
    use super::*;

    #[test]
    fn positive_lookahead_does_not_consume_the_delimiter() {
        let regex = Regex::new(r"(--[\w-]+)(?=[;\s}]|$)").unwrap();
        let captures = regex.captures("--theme;").unwrap().unwrap();

        assert_eq!(captures.get(0).unwrap().as_str(), "--theme");
        assert_eq!(captures.get(1).unwrap().as_str(), "--theme");
    }

    #[test]
    fn literal_open_bracket_inside_character_class_is_normalized() {
        let pattern = r"(^|[\s>+\~]+)((?:\\[.+?\\]|[^\s>+\~=[])+)";
        let normalized = normalize_legacy_regex_braces(pattern);

        assert_eq!(normalized, r"(^|[\s>+\~]+)((?:\\[.+?\\]|[^\s>+\~=\[])+)");

        let regex = Regex::new(&normalized).unwrap();
        assert!(regex.is_match(".foo").unwrap());
        assert!(regex.is_match("div > span").unwrap());
    }

    #[test]
    fn numbered_backreference_matches_the_opening_tag_name() {
        let pattern = r"\x3c(script|style)([\s\S]*?)\x3e([\s\S]*?)\x3c\/\1\x3e";
        let regex = Regex::new(pattern).unwrap();

        let input = "<script type='module'>const answer = 42;</script>";
        let captures = regex.captures(input).unwrap().unwrap();

        assert_eq!(captures.get(1).unwrap().as_str(), "script");
        assert_eq!(captures.get(3).unwrap().as_str(), "const answer = 42;");
        assert!(
            regex
                .captures("<script>wrong closing tag</style>")
                .unwrap()
                .is_none()
        );
    }
}

type PromiseStateRef = Rc<RefCell<PromiseCell>>;

#[derive(Clone)]
enum PromiseStatus {
    Pending,
    Fulfilled(Value),
    Rejected(Value),
}

struct PromiseReaction {
    on_fulfilled: Option<Value>,
    on_rejected: Option<Value>,
    next: PromiseStateRef,
}

struct PromiseCell {
    status: PromiseStatus,
    reactions: Vec<PromiseReaction>,
}

struct PromiseHostObject {
    state: PromiseStateRef,
    properties: RefCell<HashMap<String, Value>>,
}

impl std::fmt::Debug for PromiseHostObject {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("PromiseHostObject").finish()
    }
}

fn promise_is_callable(value: &Value) -> bool {
    matches!(value, Value::Function(_) | Value::NativeFunction(_))
}

fn promise_new_state() -> PromiseStateRef {
    Rc::new(RefCell::new(PromiseCell {
        status: PromiseStatus::Pending,
        reactions: Vec::new(),
    }))
}

fn promise_value(state: PromiseStateRef) -> Value {
    Value::HostObject(Rc::new(PromiseHostObject {
        state,
        properties: RefCell::new(HashMap::new()),
    }))
}

fn promise_with_status(status: PromiseStatus) -> Value {
    let state = promise_new_state();
    state.borrow_mut().status = status;
    promise_value(state)
}

fn promise_run_reaction(
    reaction: PromiseReaction,
    settled: PromiseStatus,
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    let (handler, input) = match &settled {
        PromiseStatus::Fulfilled(value) => (reaction.on_fulfilled, value.clone()),
        PromiseStatus::Rejected(reason) => (reaction.on_rejected, reason.clone()),
        PromiseStatus::Pending => return Ok(()),
    };

    let next_status = match handler.filter(promise_is_callable) {
        Some(handler) => match context.call_value(handler, vec![input]) {
            Ok(value) => PromiseStatus::Fulfilled(value),
            Err(error @ JsError::LimitExceeded(_)) => return Err(error),
            Err(error) => PromiseStatus::Rejected(js_error_to_value(error)),
        },
        None => settled,
    };

    promise_settle(&reaction.next, next_status, context)
}

fn promise_settle(
    state: &PromiseStateRef,
    settled: PromiseStatus,
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    let reactions = {
        let mut promise = state.borrow_mut();

        if !matches!(&promise.status, PromiseStatus::Pending) {
            return Ok(());
        }

        promise.status = settled.clone();
        std::mem::take(&mut promise.reactions)
    };

    for reaction in reactions {
        promise_run_reaction(reaction, settled.clone(), context)?;
    }

    Ok(())
}

fn promise_enqueue_reaction(
    state: &PromiseStateRef,
    reaction: PromiseReaction,
    context: &mut CallContext<'_>,
) -> Result<(), JsError> {
    let settled = {
        let mut promise = state.borrow_mut();
        let current = promise.status.clone();

        if matches!(&current, PromiseStatus::Pending) {
            promise.reactions.push(reaction);
            return Ok(());
        }

        current
    };

    promise_run_reaction(reaction, settled, context)
}

fn promise_then(
    state: &PromiseStateRef,
    on_fulfilled: Option<Value>,
    on_rejected: Option<Value>,
    context: &mut CallContext<'_>,
) -> Result<Value, JsError> {
    let next = promise_new_state();

    promise_enqueue_reaction(
        state,
        PromiseReaction {
            on_fulfilled,
            on_rejected,
            next: next.clone(),
        },
        context,
    )?;

    Ok(promise_value(next))
}

fn promise_resolve(arguments: &[Value]) -> Result<Value, JsError> {
    let value = arguments.first().cloned().unwrap_or(Value::Undefined);

    if let Value::HostObject(host) = &value {
        if host.as_any().is::<PromiseHostObject>() {
            return Ok(value);
        }
    }

    Ok(promise_with_status(PromiseStatus::Fulfilled(value)))
}

fn promise_reject(arguments: &[Value]) -> Result<Value, JsError> {
    let reason = arguments.first().cloned().unwrap_or(Value::Undefined);
    Ok(promise_with_status(PromiseStatus::Rejected(reason)))
}

impl HostObject for PromiseHostObject {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn get(&self, property: &str) -> Result<Value, JsError> {
        if let Some(value) = self.properties.borrow().get(property).cloned() {
            return Ok(value);
        }

        let state = self.state.clone();

        match property {
            "then" => Ok(Value::native_function_with_context(
                "then",
                move |arguments, context| {
                    promise_then(
                        &state,
                        arguments.first().cloned(),
                        arguments.get(1).cloned(),
                        context,
                    )
                },
            )),
            "catch" => Ok(Value::native_function_with_context(
                "catch",
                move |arguments, context| {
                    promise_then(&state, None, arguments.first().cloned(), context)
                },
            )),
            "finally" => Ok(Value::native_function_with_context(
                "finally",
                move |arguments, context| {
                    let Some(callback) = arguments
                        .first()
                        .filter(|value| promise_is_callable(value))
                        .cloned()
                    else {
                        return promise_then(&state, None, None, context);
                    };

                    let fulfilled_callback = callback.clone();
                    let fulfilled = Value::native_function_with_context(
                        "finallyFulfilled",
                        move |arguments, context| {
                            context.call_value(fulfilled_callback.clone(), Vec::new())?;
                            Ok(arguments.first().cloned().unwrap_or(Value::Undefined))
                        },
                    );

                    let rejected_callback = callback;
                    let rejected = Value::native_function_with_context(
                        "finallyRejected",
                        move |arguments, context| {
                            context.call_value(rejected_callback.clone(), Vec::new())?;
                            Err(JsError::Thrown(
                                arguments.first().cloned().unwrap_or(Value::Undefined),
                            ))
                        },
                    );

                    promise_then(&state, Some(fulfilled), Some(rejected), context)
                },
            )),
            _ => Ok(Value::Undefined),
        }
    }

    fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
        self.properties
            .borrow_mut()
            .insert(property.to_owned(), value);
        Ok(())
    }

    fn delete(&self, property: &str) -> Result<bool, JsError> {
        if matches!(property, "then" | "catch" | "finally") {
            return Ok(false);
        }

        Ok(self.properties.borrow_mut().remove(property).is_some())
    }

    fn has_property(&self, property: &str) -> Result<bool, JsError> {
        Ok(self.properties.borrow().contains_key(property)
            || matches!(property, "then" | "catch" | "finally"))
    }

    fn own_property_keys(
        &self,
        _include_non_enumerable: bool,
    ) -> Result<Option<Vec<String>>, JsError> {
        Ok(Some(self.properties.borrow().keys().cloned().collect()))
    }
}

fn construct_promise(
    arguments: &[Value],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    let executor = arguments
        .first()
        .cloned()
        .ok_or_else(|| JsError::Type("Promise executor is required".into()))?;

    if !promise_is_callable(&executor) {
        return Err(JsError::Type("Promise executor must be callable".into()));
    }

    let state = promise_new_state();

    let resolve_state = state.clone();
    let resolve = Value::native_function_with_context("resolve", move |arguments, context| {
        let value = arguments.first().cloned().unwrap_or(Value::Undefined);
        promise_settle(&resolve_state, PromiseStatus::Fulfilled(value), context)?;
        Ok(Value::Undefined)
    });

    let reject_state = state.clone();
    let reject = Value::native_function_with_context("reject", move |arguments, context| {
        let reason = arguments.first().cloned().unwrap_or(Value::Undefined);
        promise_settle(&reject_state, PromiseStatus::Rejected(reason), context)?;
        Ok(Value::Undefined)
    });

    if let Err(error) =
        runtime.call_with_this(executor, Value::Undefined, vec![resolve, reject], budget)
    {
        if matches!(&error, JsError::LimitExceeded(_)) {
            return Err(error);
        }

        let mut context = CallContext { runtime, budget };
        promise_settle(
            &state,
            PromiseStatus::Rejected(js_error_to_value(error)),
            &mut context,
        )?;
    }

    Ok(promise_value(state))
}

fn report_non_callable(site: &str, value: &Value) {
    if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_none() {
        return;
    }

    let description = match value {
        Value::Undefined => "undefined".to_owned(),
        Value::Null => "null".to_owned(),
        Value::Boolean(value) => format!("boolean({value})"),
        Value::Number(value) => format!("number({value})"),
        Value::String(value) => {
            let preview: String = value.chars().take(80).collect();
            format!("string({preview:?})")
        }
        Value::Function(function) => format!("function({})", function.name),
        Value::Object(object) => {
            let count = object
                .try_borrow()
                .map(|value| value.properties.len())
                .unwrap_or(0);
            format!("object(properties={count})")
        }
        Value::Array(array) => {
            let length = array
                .elements
                .try_borrow()
                .map(|value| value.len())
                .unwrap_or(0);
            format!("array(length={length})")
        }
        Value::NativeFunction(function) => format!("native-function({})", function.name),
        Value::HostObject(_) => "host-object".to_owned(),
        Value::ModuleNamespace(_) => "module-namespace".to_owned(),
    };

    eprintln!("Katz JS non-callable diagnostic: site={site}, callee={description}");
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
            holes: RefCell::new(HashSet::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            prototype: RefCell::new(None),
        })))
    }

    /// Creates a native function backed by trusted embedding code.
    pub fn native_function<F>(name: impl Into<String>, callback: F) -> Self
    where
        F: Fn(&[Value]) -> Result<Value, JsError> + 'static,
    {
        Self::NativeFunction(Rc::new(NativeFunctionValue {
            name: name.into(),
            properties: RefCell::new(HashMap::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::Host(Rc::new(callback)),
            object_prototype: RefCell::new(None),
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
            properties: RefCell::new(HashMap::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::HostWithContext(Rc::new(callback)),
            object_prototype: RefCell::new(None),
        }))
    }

    /// Read an own data property from a plain JavaScript object.
    ///
    /// This deliberately does not invoke accessors or expose internal storage.
    pub fn get_own_property(&self, property: &str) -> Option<Value> {
        match self {
            Self::Object(object) => object.try_borrow().ok()?.properties.get(property).cloned(),
            Self::Function(function) => function
                .properties
                .try_borrow()
                .ok()?
                .get(property)
                .cloned(),
            Self::NativeFunction(function) => function
                .properties
                .try_borrow()
                .ok()?
                .get(property)
                .cloned(),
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
    Thrown(Value),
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
            Self::Thrown(value) => write!(
                formatter,
                "Uncaught JavaScript exception: {}",
                value.to_js_string()
            ),
        }
    }
}

impl std::error::Error for JsError {}

fn make_error_value(name: &str, message: String) -> Value {
    make_error_value_with_prototype(name, message, None)
}

fn make_error_value_with_prototype(name: &str, message: String, prototype: Option<Value>) -> Value {
    let mut properties = HashMap::new();
    properties.insert("name".to_owned(), Value::String(name.to_owned()));
    properties.insert("message".to_owned(), Value::String(message));

    Value::Object(Rc::new(RefCell::new(ObjectValue {
        properties,
        accessors: HashMap::new(),
        prototype,
        frozen: std::cell::Cell::new(false),
        non_enumerable: HashSet::new(),
    })))
}

fn make_error_constructor(name: &'static str, parent_prototype: Value) -> Value {
    let prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
        properties: HashMap::from([
            ("name".to_owned(), Value::String(name.to_owned())),
            ("message".to_owned(), Value::String(String::new())),
        ]),
        accessors: HashMap::new(),
        prototype: Some(parent_prototype),
        frozen: std::cell::Cell::new(false),
        non_enumerable: HashSet::new(),
    })));

    let instance_prototype = prototype.clone();

    let constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
        name: name.to_owned(),
        properties: RefCell::new(HashMap::from([
            ("prototype".to_owned(), prototype.clone()),
            ("length".to_owned(), Value::Number(1.0)),
        ])),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::from(["prototype".to_owned(), "length".to_owned()])),
        kind: NativeFunctionKind::HostConstructor(Rc::new(move |arguments: &[Value]| {
            let message = match arguments.first() {
                None | Some(Value::Undefined) => String::new(),
                Some(value) => value.to_js_string(),
            };

            Ok(make_error_value_with_prototype(
                name,
                message,
                Some(instance_prototype.clone()),
            ))
        })),
        object_prototype: RefCell::new(None),
    }));

    if let Value::Object(prototype_object) = &prototype {
        let mut prototype_object = prototype_object.borrow_mut();
        prototype_object
            .properties
            .insert("constructor".to_owned(), constructor.clone());
        prototype_object
            .non_enumerable
            .insert("constructor".to_owned());
    }

    constructor
}

fn is_error_constructor_name(name: &str) -> bool {
    matches!(
        name,
        "Error"
            | "EvalError"
            | "RangeError"
            | "ReferenceError"
            | "SyntaxError"
            | "TypeError"
            | "URIError"
    )
}

fn js_error_to_value(error: JsError) -> Value {
    let (name, message) = match error {
        JsError::Syntax(message) => ("SyntaxError", message),
        JsError::Reference(message) => ("ReferenceError", message),
        JsError::Type(message) => ("TypeError", message),
        JsError::LimitExceeded(limit) => ("Error", format!("Execution limit exceeded: {limit}")),
        JsError::Unsupported(message) => ("Error", message),
        JsError::Thrown(value) => return value,
    };

    make_error_value(name, message)
}

const MAX_VARIABLE_DECLARATORS: usize = 16_384;

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64),
    String(String),
    RegexLiteral(String, String),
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
    Do,
    For,
    Switch,
    Try,
    Catch,
    Finally,
    Throw,
    Function,
    New,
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
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
    PercentAssign,
    ShiftLeftAssign,
    ShiftRightAssign,
    UnsignedShiftRightAssign,
    BitAndAssign,
    BitOrAssign,
    BitXorAssign,
    Minus,
    Increment,
    Decrement,
    Star,
    Slash,
    Percent,
    BitAnd,
    BitOr,
    BitXor,
    BitNot,
    ShiftLeft,
    ShiftRight,
    UnsignedShiftRight,
    Assign,
    Equal,
    StrictEqual,
    NotEqual,
    StrictNotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    In,
    Instanceof,
    Typeof,
    Delete,
    Void,
    Bang,
    And,
    Or,
    NullishCoalescing,
    QuestionDot,
    Question,
    Comma,
    Eof,
}

fn property_name_from_token(token: Token) -> Option<String> {
    Some(match token {
        Token::Identifier(name) => name,
        Token::Let => "let".into(),
        Token::Const => "const".into(),
        Token::Var => "var".into(),
        Token::True => "true".into(),
        Token::False => "false".into(),
        Token::Null => "null".into(),
        Token::Undefined => "undefined".into(),
        Token::If => "if".into(),
        Token::Else => "else".into(),
        Token::While => "while".into(),
        Token::Do => "do".into(),
        Token::For => "for".into(),
        Token::Switch => "switch".into(),
        Token::Try => "try".into(),
        Token::Catch => "catch".into(),
        Token::Finally => "finally".into(),
        Token::Throw => "throw".into(),
        Token::Function => "function".into(),
        Token::New => "new".into(),
        Token::Return => "return".into(),
        Token::In => "in".into(),
        Token::Instanceof => "instanceof".into(),
        Token::Typeof => "typeof".into(),
        Token::Delete => "delete".into(),
        Token::Void => "void".into(),
        _other => return None,
    })
}

fn regex_literal_can_start(tokens: &[Token]) -> bool {
    matches!(
        tokens.last(),
        None | Some(
            Token::Assign
                | Token::PlusAssign
                | Token::MinusAssign
                | Token::StarAssign
                | Token::SlashAssign
                | Token::PercentAssign
                | Token::ShiftLeftAssign
                | Token::ShiftRightAssign
                | Token::UnsignedShiftRightAssign
                | Token::BitAndAssign
                | Token::BitOrAssign
                | Token::BitXorAssign
                | Token::LeftParen
                | Token::LeftBracket
                | Token::LeftBrace
                | Token::Colon
                | Token::Comma
                | Token::Semicolon
                | Token::Question
                | Token::Arrow
                | Token::Plus
                | Token::Minus
                | Token::Star
                | Token::Slash
                | Token::Percent
                | Token::Bang
                | Token::And
                | Token::Or
                | Token::NullishCoalescing
                | Token::Equal
                | Token::StrictEqual
                | Token::NotEqual
                | Token::StrictNotEqual
                | Token::Less
                | Token::LessEqual
                | Token::Greater
                | Token::GreaterEqual
                | Token::BitAnd
                | Token::BitOr
                | Token::BitXor
                | Token::ShiftLeft
                | Token::ShiftRight
                | Token::UnsignedShiftRight
                | Token::Return
                | Token::Do
                | Token::Else
                | Token::Void
        )
    )
}

fn is_identifier_start(character: char) -> bool {
    character.is_alphabetic() || character == '_' || character == '$'
}

fn is_identifier_continue(character: char) -> bool {
    is_identifier_start(character)
        || character.is_numeric()
        || matches!(character, '\u{200c}' | '\u{200d}')
}

fn read_unicode_identifier_escape(
    characters: &[char],
    start: usize,
) -> Result<(char, usize), JsError> {
    if characters.get(start) != Some(&'\\') || characters.get(start + 1) != Some(&'u') {
        return Err(JsError::Syntax(
            "Expected a Unicode escape in identifier".into(),
        ));
    }

    let mut index = start + 2;
    let mut codepoint = 0u32;

    if characters.get(index) == Some(&'{') {
        index += 1;
        let digits_start = index;
        let mut digit_count = 0usize;

        while index < characters.len() && characters[index] != '}' {
            let digit = characters[index].to_digit(16).ok_or_else(|| {
                JsError::Syntax("Invalid hexadecimal digit in Unicode identifier escape".into())
            })?;

            digit_count += 1;
            if digit_count > 6 {
                return Err(JsError::Syntax(
                    "Unicode identifier escape has too many digits".into(),
                ));
            }

            codepoint = codepoint
                .checked_mul(16)
                .and_then(|value| value.checked_add(digit))
                .ok_or_else(|| {
                    JsError::Syntax("Unicode identifier escape is out of range".into())
                })?;
            index += 1;
        }

        if index == digits_start || characters.get(index) != Some(&'}') {
            return Err(JsError::Syntax(
                "Unterminated or empty Unicode identifier escape".into(),
            ));
        }

        index += 1;
    } else {
        for _ in 0..4 {
            let digit = characters
                .get(index)
                .and_then(|character| character.to_digit(16))
                .ok_or_else(|| {
                    JsError::Syntax("Invalid four-digit Unicode identifier escape".into())
                })?;

            codepoint = codepoint * 16 + digit;
            index += 1;
        }
    }

    let character = char::from_u32(codepoint).ok_or_else(|| {
        JsError::Syntax("Unicode identifier escape is not a valid scalar value".into())
    })?;

    Ok((character, index))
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

        if ch == '/' && regex_literal_can_start(&tokens) {
            let mut cursor = index + 1;
            let mut in_character_class = false;
            let mut escaped = false;
            let mut closing_slash = None;

            while cursor < chars.len() {
                let current = chars[cursor];

                if current == '\n' || current == '\r' {
                    return Err(JsError::Syntax(
                        "Line terminator in regular expression literal".into(),
                    ));
                }

                if escaped {
                    escaped = false;
                } else if current == '\\' {
                    escaped = true;
                } else if current == '[' {
                    in_character_class = true;
                } else if current == ']' {
                    in_character_class = false;
                } else if current == '/' && !in_character_class {
                    closing_slash = Some(cursor);
                    break;
                }

                cursor += 1;
            }

            let closing_slash = closing_slash
                .ok_or_else(|| JsError::Syntax("Unterminated regular expression literal".into()))?;

            let pattern: String = chars[index + 1..closing_slash].iter().collect();
            cursor = closing_slash + 1;

            let flags_start = cursor;
            while cursor < chars.len() && chars[cursor].is_ascii_alphabetic() {
                cursor += 1;
            }

            let flags: String = chars[flags_start..cursor].iter().collect();
            tokens.push(Token::RegexLiteral(pattern, flags));
            index = cursor;
            continue;
        }

        if ch.is_ascii_digit()
            || (ch == '.'
                && chars
                    .get(index + 1)
                    .is_some_and(|next| next.is_ascii_digit()))
        {
            if ch == '0'
                && matches!(
                    chars.get(index + 1),
                    Some('x' | 'X' | 'b' | 'B' | 'o' | 'O')
                )
            {
                let radix = match chars[index + 1] {
                    'x' | 'X' => 16,
                    'b' | 'B' => 2,
                    'o' | 'O' => 8,
                    _ => unreachable!(),
                };

                let mut cursor = index + 2;
                let digits_start = cursor;

                while cursor < chars.len() && chars[cursor].is_digit(radix) {
                    cursor += 1;
                }

                if cursor == digits_start {
                    return Err(JsError::Syntax(
                        "Radix-prefixed number requires at least one digit".into(),
                    ));
                }

                let mut number = 0.0f64;
                for digit in &chars[digits_start..cursor] {
                    number = number * radix as f64
                        + digit.to_digit(radix).expect("validated radix digit") as f64;
                }

                tokens.push(Token::Number(number));
                index = cursor;
                continue;
            }

            let start = index;

            if ch == '.' {
                index += 1;
                while index < chars.len() && chars[index].is_ascii_digit() {
                    index += 1;
                }
            } else {
                while index < chars.len() && chars[index].is_ascii_digit() {
                    index += 1;
                }

                if index < chars.len() && chars[index] == '.' {
                    index += 1;
                    while index < chars.len() && chars[index].is_ascii_digit() {
                        index += 1;
                    }
                }
            }

            // Decimal scientific notation: 1e9, 1E9, 1.5e-3, 2e+4.
            if index < chars.len() && matches!(chars[index], 'e' | 'E') {
                index += 1;

                if index < chars.len() && matches!(chars[index], '+' | '-') {
                    index += 1;
                }

                let exponent_start = index;
                while index < chars.len() && chars[index].is_ascii_digit() {
                    index += 1;
                }

                if index == exponent_start {
                    let raw: String = chars[start..index].iter().collect();
                    return Err(JsError::Syntax(format!("Invalid numeric exponent: {raw}")));
                }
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

        if is_identifier_start(ch) || ch == '\\' {
            let mut cursor = index;
            let mut name = String::new();
            let mut first_character = true;

            while cursor < chars.len() {
                let escaped = chars[cursor] == '\\';
                let (character, next) = if escaped {
                    read_unicode_identifier_escape(&chars, cursor)?
                } else {
                    (chars[cursor], cursor + 1)
                };

                let valid = if first_character {
                    is_identifier_start(character)
                } else {
                    is_identifier_continue(character)
                };

                if !valid {
                    if escaped {
                        return Err(JsError::Syntax(
                            "Unicode escape is not valid in this identifier position".into(),
                        ));
                    }
                    break;
                }

                name.push(character);
                first_character = false;
                cursor = next;
            }

            if first_character {
                return Err(JsError::Syntax("Invalid identifier".into()));
            }

            index = cursor;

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
                "do" => Token::Do,
                "for" => Token::For,
                "switch" => Token::Switch,
                "function" => Token::Function,
                "new" => Token::New,
                "in" => Token::In,
                "instanceof" => Token::Instanceof,
                "typeof" => Token::Typeof,
                "delete" => Token::Delete,
                "void" => Token::Void,
                "try" => Token::Try,
                "catch" => Token::Catch,
                "finally" => Token::Finally,
                "throw" => Token::Throw,
                "return" => Token::Return,
                _ => Token::Identifier(name),
            });
            continue;
        }

        let remaining = &chars[index..];

        let (token, width) = if remaining.starts_with(&['.', '.', '.']) {
            (Token::Ellipsis, 3)
        } else if remaining.starts_with(&['>', '>', '>', '=']) {
            (Token::UnsignedShiftRightAssign, 4)
        } else if remaining.starts_with(&['<', '<', '=']) {
            (Token::ShiftLeftAssign, 3)
        } else if remaining.starts_with(&['>', '>', '=']) {
            (Token::ShiftRightAssign, 3)
        } else if remaining.starts_with(&['>', '>', '>']) {
            (Token::UnsignedShiftRight, 3)
        } else if remaining.starts_with(&['<', '<']) {
            (Token::ShiftLeft, 2)
        } else if remaining.starts_with(&['>', '>']) {
            (Token::ShiftRight, 2)
        } else if remaining.starts_with(&['+', '=']) {
            (Token::PlusAssign, 2)
        } else if remaining.starts_with(&['+', '+']) {
            (Token::Increment, 2)
        } else if remaining.starts_with(&['-', '=']) {
            (Token::MinusAssign, 2)
        } else if remaining.starts_with(&['-', '-']) {
            (Token::Decrement, 2)
        } else if remaining.starts_with(&['*', '=']) {
            (Token::StarAssign, 2)
        } else if remaining.starts_with(&['/', '=']) {
            (Token::SlashAssign, 2)
        } else if remaining.starts_with(&['%', '=']) {
            (Token::PercentAssign, 2)
        } else if remaining.starts_with(&['&', '=']) {
            (Token::BitAndAssign, 2)
        } else if remaining.starts_with(&['|', '=']) {
            (Token::BitOrAssign, 2)
        } else if remaining.starts_with(&['^', '=']) {
            (Token::BitXorAssign, 2)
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
        } else if remaining.starts_with(&['?', '.']) {
            (Token::QuestionDot, 2)
        } else if remaining.starts_with(&['?', '?']) {
            (Token::NullishCoalescing, 2)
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
                '&' => Token::BitAnd,
                '|' => Token::BitOr,
                '^' => Token::BitXor,
                '~' => Token::BitNot,
                '=' => Token::Assign,
                '<' => Token::Less,
                '>' => Token::Greater,
                '!' => Token::Bang,
                '?' => Token::Question,
                ',' => Token::Comma,
                _ => {
                    if ch == '\\' && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                        let start = index.saturating_sub(40);
                        let end = (index + 41).min(chars.len());
                        let context: String = chars[start..end].iter().collect();
                        eprintln!(
                            "Katz JS tokenizer backslash diagnostic: char_index={index}, context={context:?}"
                        );
                    }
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
    Regex(String, String),
    Variable(String),
    Object(Vec<ObjectProperty>),
    Array(Vec<Expr>),
    Spread(Box<Expr>),
    Sequence(Vec<Expr>),
    Function(Option<String>, Vec<String>, Vec<Stmt>),
    Member(Box<Expr>, String),
    ComputedMember(Box<Expr>, Box<Expr>),
    Group(Box<Expr>),
    OptionalChain(Box<Expr>, Vec<ChainSegment>),
    Conditional(Box<Expr>, Box<Expr>, Box<Expr>),
    Unary(Token, Box<Expr>),
    Update(Box<Expr>, i8, bool),
    Binary(Box<Expr>, Token, Box<Expr>),
    Assign(Box<Expr>, Box<Expr>),
    CompoundAssign(Box<Expr>, Token, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    New(Box<Expr>, Vec<Expr>),
}

#[derive(Clone, Debug)]
enum ChainSegment {
    Member {
        property: String,
        optional: bool,
    },
    ComputedMember {
        property: Box<Expr>,
        optional: bool,
    },
    Call {
        arguments: Vec<Expr>,
        optional: bool,
    },
}

#[derive(Clone, Debug)]
enum Stmt {
    Empty,
    Break(Option<String>),
    Label(String, Box<Stmt>),
    Expression(Expr),
    Declaration(String, Expr, bool),
    VarDeclaration(Vec<(String, Option<Expr>)>),
    Block(Vec<Stmt>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    DoWhile(Box<Stmt>, Expr),
    For(Option<Box<Stmt>>, Option<Expr>, Option<Expr>, Box<Stmt>),
    ForIn(ForInBinding, Expr, Box<Stmt>),
    Switch(Expr, Vec<(Option<Expr>, Vec<Stmt>)>),
    Try(
        Box<Stmt>,
        Option<(Option<String>, Box<Stmt>)>,
        Option<Box<Stmt>>,
    ),
    FunctionDeclaration(String, Vec<String>, Vec<Stmt>),
    Return(Option<Expr>),
    Throw(Expr),
}

#[derive(Clone, Debug)]
enum ObjectProperty {
    Data(String, Expr),
    Getter(String, Vec<Stmt>),
    Setter(String, String, Vec<Stmt>),
    Method(String, Vec<String>, Vec<Stmt>),
}

#[derive(Clone, Debug)]
enum ForInBinding {
    Existing(String),
    Var(String),
    Lexical(String, bool),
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
    hoisted_declaration: bool,
    // Captured scopes share binding cells so closures see later assignments.
    closure: Vec<Scope>,
    // Internal [[Prototype]], distinct from the public constructor .prototype.
    prototype: Rc<RefCell<Value>>,
    object_prototype: RefCell<Option<Value>>,
    properties: RefCell<HashMap<String, Value>>,
    frozen: std::cell::Cell<bool>,
    non_enumerable: RefCell<HashSet<String>>,
    global_this_on_undefined: bool,
}

impl FunctionValue {
    fn new(
        name: String,
        parameters: Vec<String>,
        body: Vec<Stmt>,
        closure: Vec<Scope>,
        object_prototype: Value,
    ) -> Self {
        let prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::new(),
            accessors: HashMap::new(),
            prototype: Some(object_prototype),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::new(),
        })));

        Self {
            name,
            parameters,
            body,
            hoisted_declaration: false,
            closure,
            prototype: Rc::new(RefCell::new(prototype)),
            object_prototype: RefCell::new(None),
            properties: RefCell::new(HashMap::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            global_this_on_undefined: false,
        }
    }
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
            let statement = match self.statement() {
                Ok(statement) => statement,
                Err(error) => {
                    if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                        let start = self.position.saturating_sub(16);
                        let end = (self.position + 17).min(self.tokens.len());
                        eprintln!(
                            "Katz JS parser failure context: token_position={}, current={:?}, around={:?}",
                            self.position,
                            self.current(),
                            &self.tokens[start..end]
                        );
                    }
                    return Err(error);
                }
            };
            statements.push(statement);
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
            Token::Do => Ok(("do".into(), false)),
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
            Token::Semicolon => {
                self.advance();
                Ok(Stmt::Empty)
            }

            // Keep `break` contextual so it remains valid in property names.
            Token::Identifier(name) if name == "break" => {
                self.advance();

                let label = match self.current().clone() {
                    Token::Identifier(label) => {
                        self.advance();
                        Some(label)
                    }
                    _ => None,
                };

                self.optional_semicolon();
                Ok(Stmt::Break(label))
            }

            Token::Identifier(_) if self.tokens.get(self.position + 1) == Some(&Token::Colon) => {
                let label = match self.advance() {
                    Token::Identifier(label) => label,
                    _ => unreachable!("label guard requires an identifier"),
                };

                self.consume(Token::Colon)?;
                let body = Box::new(self.statement()?);
                Ok(Stmt::Label(label, body))
            }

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
                        Some(self.assignment()?)
                    } else {
                        None
                    };

                    declarations.push((name, initializer));

                    if declarations.len() > MAX_VARIABLE_DECLARATORS {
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
                let initializer = self.assignment()?;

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

            Token::Do => {
                self.advance();
                let body = Box::new(self.statement()?);
                self.consume(Token::While)?;
                self.consume(Token::LeftParen)?;
                let condition = self.expression()?;
                self.consume(Token::RightParen)?;
                self.optional_semicolon();
                Ok(Stmt::DoWhile(body, condition))
            }

            Token::While => {
                self.advance();
                self.consume(Token::LeftParen)?;
                let condition = self.expression()?;
                self.consume(Token::RightParen)?;
                let body = Box::new(self.statement()?);
                Ok(Stmt::While(condition, body))
            }

            Token::For => {
                self.advance();
                self.consume(Token::LeftParen)?;

                let existing_for_in = match self.current() {
                    Token::Identifier(name)
                        if self.tokens.get(self.position + 1) == Some(&Token::In) =>
                    {
                        Some(name.clone())
                    }
                    _ => None,
                };

                if let Some(name) = existing_for_in {
                    self.advance();
                    self.consume(Token::In)?;
                    let iterable = self.expression()?;
                    self.consume(Token::RightParen)?;
                    let body = Box::new(self.statement()?);
                    return Ok(Stmt::ForIn(ForInBinding::Existing(name), iterable, body));
                }

                let initializer = match self.current() {
                    Token::Semicolon => None,

                    Token::Var => {
                        self.advance();
                        let mut declarations = Vec::new();

                        loop {
                            let name = match self.advance() {
                                Token::Identifier(name) => name,
                                other => {
                                    return Err(JsError::Syntax(format!(
                                        "Expected variable name in for initializer, found {other:?}"
                                    )));
                                }
                            };

                            if *self.current() == Token::In {
                                self.advance();
                                let iterable = self.expression()?;
                                self.consume(Token::RightParen)?;
                                let body = Box::new(self.statement()?);
                                return Ok(Stmt::ForIn(ForInBinding::Var(name), iterable, body));
                            }

                            let value = if *self.current() == Token::Assign {
                                self.advance();
                                Some(self.assignment()?)
                            } else {
                                None
                            };

                            declarations.push((name, value));

                            if declarations.len() > MAX_VARIABLE_DECLARATORS {
                                return Err(JsError::LimitExceeded("variable declarations"));
                            }

                            if *self.current() != Token::Comma {
                                break;
                            }
                            self.advance();
                        }

                        Some(Box::new(Stmt::VarDeclaration(declarations)))
                    }

                    Token::Let | Token::Const => {
                        let constant = self.advance() == Token::Const;

                        let name = match self.advance() {
                            Token::Identifier(name) => name,
                            other => {
                                return Err(JsError::Syntax(format!(
                                    "Expected variable name in for initializer, found {other:?}"
                                )));
                            }
                        };

                        if *self.current() == Token::In {
                            self.advance();
                            let iterable = self.expression()?;
                            self.consume(Token::RightParen)?;
                            let body = Box::new(self.statement()?);
                            return Ok(Stmt::ForIn(
                                ForInBinding::Lexical(name, constant),
                                iterable,
                                body,
                            ));
                        }

                        let value = if *self.current() == Token::Assign {
                            self.advance();
                            self.assignment()?
                        } else if constant {
                            return Err(JsError::Syntax(
                                "A const declaration requires an initializer".into(),
                            ));
                        } else {
                            Expr::Literal(Value::Undefined)
                        };

                        Some(Box::new(Stmt::Declaration(name, value, constant)))
                    }

                    _ => Some(Box::new(Stmt::Expression(self.expression()?))),
                };

                self.consume(Token::Semicolon)?;

                let condition = if *self.current() == Token::Semicolon {
                    None
                } else {
                    Some(self.expression()?)
                };

                self.consume(Token::Semicolon)?;

                let update = if *self.current() == Token::RightParen {
                    None
                } else {
                    Some(self.expression()?)
                };

                self.consume(Token::RightParen)?;
                let body = Box::new(self.statement()?);

                Ok(Stmt::For(initializer, condition, update, body))
            }

            Token::Switch => {
                self.advance();
                self.consume(Token::LeftParen)?;
                let discriminant = self.expression()?;
                self.consume(Token::RightParen)?;
                self.consume(Token::LeftBrace)?;

                let mut cases = Vec::new();
                let mut has_default = false;

                while *self.current() != Token::RightBrace {
                    if *self.current() == Token::Eof {
                        return Err(JsError::Syntax("Unterminated switch statement".into()));
                    }

                    let test = match self.current() {
                        Token::Identifier(name) if name == "case" => {
                            self.advance();
                            Some(self.expression()?)
                        }
                        Token::Identifier(name) if name == "default" => {
                            if has_default {
                                return Err(JsError::Syntax(
                                    "Duplicate default clause in switch".into(),
                                ));
                            }
                            has_default = true;
                            self.advance();
                            None
                        }
                        other => {
                            return Err(JsError::Syntax(format!(
                                "Expected case or default in switch, found {other:?}"
                            )));
                        }
                    };

                    self.consume(Token::Colon)?;

                    let mut statements = Vec::new();
                    while *self.current() != Token::RightBrace
                        && *self.current() != Token::Eof
                        && !matches!(
                            self.current(),
                            Token::Identifier(name) if name == "case" || name == "default"
                        )
                    {
                        statements.push(self.statement()?);
                    }

                    cases.push((test, statements));

                    if cases.len() > MAX_ARRAY_LENGTH {
                        return Err(JsError::LimitExceeded("switch clauses"));
                    }
                }

                self.consume(Token::RightBrace)?;
                Ok(Stmt::Switch(discriminant, cases))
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
                        if *self.current() == Token::RightParen {
                            break;
                        }
                    }
                }

                self.consume(Token::RightParen)?;
                let body = self.block_contents()?;

                Ok(Stmt::FunctionDeclaration(name, parameters, body))
            }

            Token::Try => {
                self.advance();
                let body = Box::new(Stmt::Block(self.block_contents()?));

                let catch_clause = if *self.current() == Token::Catch {
                    self.advance();

                    let binding = if *self.current() == Token::LeftParen {
                        self.advance();
                        let name = match self.advance() {
                            Token::Identifier(name) => name,
                            other => {
                                return Err(JsError::Syntax(format!(
                                    "Expected catch binding, found {other:?}"
                                )));
                            }
                        };
                        self.consume(Token::RightParen)?;
                        Some(name)
                    } else {
                        None
                    };

                    let catch_body = Box::new(Stmt::Block(self.block_contents()?));
                    Some((binding, catch_body))
                } else {
                    None
                };

                let finally_body = if *self.current() == Token::Finally {
                    self.advance();
                    Some(Box::new(Stmt::Block(self.block_contents()?)))
                } else {
                    None
                };

                if catch_clause.is_none() && finally_body.is_none() {
                    return Err(JsError::Syntax(
                        "A try statement requires catch or finally".into(),
                    ));
                }

                Ok(Stmt::Try(body, catch_clause, finally_body))
            }

            Token::Throw => {
                self.advance();

                if matches!(
                    self.current(),
                    Token::Semicolon | Token::RightBrace | Token::Eof
                ) {
                    return Err(JsError::Syntax(
                        "A throw statement requires an expression".into(),
                    ));
                }

                let expression = self.expression()?;
                if *self.current() == Token::Semicolon {
                    self.advance();
                }

                Ok(Stmt::Throw(expression))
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
        let first = self.assignment()?;
        if *self.current() != Token::Comma {
            return Ok(first);
        }

        let mut expressions = vec![first];
        while *self.current() == Token::Comma {
            self.advance();
            expressions.push(self.assignment()?);
        }

        Ok(Expr::Sequence(expressions))
    }

    fn assignment(&mut self) -> Result<Expr, JsError> {
        let expression = self.conditional()?;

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

        let compound_operator = match self.current() {
            Token::PlusAssign
            | Token::MinusAssign
            | Token::StarAssign
            | Token::SlashAssign
            | Token::PercentAssign
            | Token::ShiftLeftAssign
            | Token::ShiftRightAssign
            | Token::UnsignedShiftRightAssign
            | Token::BitAndAssign
            | Token::BitOrAssign
            | Token::BitXorAssign => Some(self.advance()),
            _ => None,
        };

        if let Some(operator) = compound_operator {
            let value = self.assignment()?;

            if matches!(
                &expression,
                Expr::Variable(_) | Expr::Member(_, _) | Expr::ComputedMember(_, _)
            ) {
                return Ok(Expr::CompoundAssign(
                    Box::new(expression),
                    operator,
                    Box::new(value),
                ));
            }

            return Err(JsError::Syntax("Invalid compound assignment target".into()));
        }

        Ok(expression)
    }

    fn conditional(&mut self) -> Result<Expr, JsError> {
        let condition = self.logical_or()?;

        if *self.current() != Token::Question {
            return Ok(condition);
        }

        self.advance();
        let consequent = self.assignment()?;
        self.consume(Token::Colon)?;
        let alternate = self.assignment()?;

        Ok(Expr::Conditional(
            Box::new(condition),
            Box::new(consequent),
            Box::new(alternate),
        ))
    }

    fn logical_or(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.logical_and()?;

        while matches!(self.current(), Token::Or | Token::NullishCoalescing) {
            let operator = self.advance();
            let right = self.logical_and()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn logical_and(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.bitwise_or()?;

        while *self.current() == Token::And {
            let operator = self.advance();
            let right = self.bitwise_or()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn bitwise_or(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.bitwise_xor()?;
        while *self.current() == Token::BitOr {
            let operator = self.advance();
            let right = self.bitwise_xor()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }
        Ok(expression)
    }

    fn bitwise_xor(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.bitwise_and()?;
        while *self.current() == Token::BitXor {
            let operator = self.advance();
            let right = self.bitwise_and()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }
        Ok(expression)
    }

    fn bitwise_and(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.equality()?;
        while *self.current() == Token::BitAnd {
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
        let mut expression = self.shift()?;

        while matches!(
            self.current(),
            Token::Less
                | Token::LessEqual
                | Token::Greater
                | Token::GreaterEqual
                | Token::In
                | Token::Instanceof
        ) {
            let operator = self.advance();
            let right = self.shift()?;
            expression = Expr::Binary(Box::new(expression), operator, Box::new(right));
        }

        Ok(expression)
    }

    fn shift(&mut self) -> Result<Expr, JsError> {
        let mut expression = self.term()?;
        while matches!(
            self.current(),
            Token::ShiftLeft | Token::ShiftRight | Token::UnsignedShiftRight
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
        if matches!(self.current(), Token::Increment | Token::Decrement) {
            let operator = self.advance();
            let target = self.unary()?;

            if !matches!(
                &target,
                Expr::Variable(_) | Expr::Member(_, _) | Expr::ComputedMember(_, _)
            ) {
                return Err(JsError::Syntax("Invalid increment target".into()));
            }

            let delta = if operator == Token::Increment { 1 } else { -1 };
            return Ok(Expr::Update(Box::new(target), delta, true));
        }

        if matches!(
            self.current(),
            Token::Bang
                | Token::Minus
                | Token::Plus
                | Token::BitNot
                | Token::Typeof
                | Token::Delete
                | Token::Void
        ) {
            let operator = self.advance();
            return Ok(Expr::Unary(operator, Box::new(self.unary()?)));
        }

        self.call()
    }

    fn call_arguments(&mut self) -> Result<Vec<Expr>, JsError> {
        self.consume(Token::LeftParen)?;
        let mut arguments = Vec::new();

        if *self.current() != Token::RightParen {
            loop {
                arguments.push(self.assignment()?);

                if arguments.len() > 255 {
                    return Err(JsError::LimitExceeded("function arguments"));
                }

                if *self.current() != Token::Comma {
                    break;
                }

                self.advance();
                if *self.current() == Token::RightParen {
                    break;
                }
            }
        }

        self.consume(Token::RightParen)?;
        Ok(arguments)
    }

    fn new_expression(&mut self) -> Result<Expr, JsError> {
        self.consume(Token::New)?;

        let mut constructor = if *self.current() == Token::New {
            self.new_expression()?
        } else {
            self.primary()?
        };

        // Member access belongs to the constructor expression. The first
        // following argument list belongs to the new expression itself.
        loop {
            match self.current() {
                Token::Dot => {
                    self.advance();
                    let token = self.advance();
                    let property = property_name_from_token(token.clone()).ok_or_else(|| {
                        JsError::Syntax(format!(
                            "Expected constructor property after '.', found {token:?}"
                        ))
                    })?;
                    constructor = Expr::Member(Box::new(constructor), property);
                }
                Token::LeftBracket => {
                    self.advance();
                    let property = self.expression()?;
                    self.consume(Token::RightBracket)?;
                    constructor = Expr::ComputedMember(Box::new(constructor), Box::new(property));
                }
                _ => break,
            }
        }

        let arguments = if *self.current() == Token::LeftParen {
            self.call_arguments()?
        } else {
            Vec::new()
        };

        Ok(Expr::New(Box::new(constructor), arguments))
    }

    fn call(&mut self) -> Result<Expr, JsError> {
        let mut expression = if *self.current() == Token::New {
            self.new_expression()?
        } else {
            self.primary()?
        };

        loop {
            match self.current() {
                Token::LeftParen => {
                    let arguments = self.call_arguments()?;

                    if matches!(&expression, Expr::OptionalChain(..)) {
                        expression = append_chain_segment(
                            expression,
                            ChainSegment::Call {
                                arguments,
                                optional: false,
                            },
                        );
                    } else {
                        expression = Expr::Call(Box::new(expression), arguments);
                    }
                }

                Token::Dot => {
                    self.advance();

                    let token = self.advance();
                    let property = property_name_from_token(token.clone()).ok_or_else(|| {
                        JsError::Syntax(format!(
                            "Expected property name after '.', found {token:?}"
                        ))
                    })?;

                    if matches!(&expression, Expr::OptionalChain(..)) {
                        expression = append_chain_segment(
                            expression,
                            ChainSegment::Member {
                                property,
                                optional: false,
                            },
                        );
                    } else {
                        expression = Expr::Member(Box::new(expression), property);
                    }
                }

                Token::LeftBracket => {
                    self.advance();
                    let property = self.expression()?;
                    self.consume(Token::RightBracket)?;

                    if matches!(&expression, Expr::OptionalChain(..)) {
                        expression = append_chain_segment(
                            expression,
                            ChainSegment::ComputedMember {
                                property: Box::new(property),
                                optional: false,
                            },
                        );
                    } else {
                        expression = Expr::ComputedMember(Box::new(expression), Box::new(property));
                    }
                }

                Token::Increment | Token::Decrement => {
                    let operator = self.advance();

                    if !matches!(
                        &expression,
                        Expr::Variable(_) | Expr::Member(_, _) | Expr::ComputedMember(_, _)
                    ) {
                        return Err(JsError::Syntax("Invalid increment target".into()));
                    }

                    let delta = if operator == Token::Increment { 1 } else { -1 };
                    expression = Expr::Update(Box::new(expression), delta, false);
                }

                Token::QuestionDot => {
                    self.advance();

                    let segment = match self.current() {
                        Token::LeftParen => ChainSegment::Call {
                            arguments: self.call_arguments()?,
                            optional: true,
                        },

                        Token::LeftBracket => {
                            self.advance();
                            let property = self.expression()?;
                            self.consume(Token::RightBracket)?;

                            ChainSegment::ComputedMember {
                                property: Box::new(property),
                                optional: true,
                            }
                        }

                        token if property_name_from_token((*token).clone()).is_some() => {
                            let property = property_name_from_token(self.advance())
                                .expect("property-name token was checked above");

                            ChainSegment::Member {
                                property,
                                optional: true,
                            }
                        }

                        other => {
                            return Err(JsError::Syntax(format!(
                                "Expected property, computed property, or call after '?.', found {other:?}"
                            )));
                        }
                    };

                    expression = append_chain_segment(expression, segment);
                }

                _ => break,
            }
        }

        Ok(expression)
    }

    fn object_property_key(token: Token) -> Result<(String, bool), JsError> {
        match token {
            Token::Identifier(name) => Ok((name, true)),
            Token::String(name) => Ok((name, false)),
            Token::Number(value) => Ok((Value::Number(value).to_js_string(), false)),
            Token::True => Ok(("true".into(), false)),
            Token::False => Ok(("false".into(), false)),
            Token::Null => Ok(("null".into(), false)),
            Token::Undefined => Ok(("undefined".into(), false)),
            Token::Let => Ok(("let".into(), false)),
            Token::Const => Ok(("const".into(), false)),
            Token::Var => Ok(("var".into(), false)),
            Token::If => Ok(("if".into(), false)),
            Token::Else => Ok(("else".into(), false)),
            Token::While => Ok(("while".into(), false)),
            Token::Do => Ok(("do".into(), false)),
            Token::For => Ok(("for".into(), false)),
            Token::Switch => Ok(("switch".into(), false)),
            Token::Function => Ok(("function".into(), false)),
            Token::New => Ok(("new".into(), false)),
            Token::In => Ok(("in".into(), false)),
            Token::Instanceof => Ok(("instanceof".into(), false)),
            Token::Return => Ok(("return".into(), false)),
            Token::Delete => Ok(("delete".into(), false)),
            Token::Void => Ok(("void".into(), false)),
            Token::Try => Ok(("try".into(), false)),
            Token::Catch => Ok(("catch".into(), false)),
            Token::Finally => Ok(("finally".into(), false)),
            Token::Throw => Ok(("throw".into(), false)),
            other => Err(JsError::Syntax(format!(
                "Invalid object property name: {other:?}"
            ))),
        }
    }

    fn object_method_parameters(&mut self) -> Result<Vec<String>, JsError> {
        self.consume(Token::LeftParen)?;
        let mut parameters = Vec::new();

        if *self.current() != Token::RightParen {
            loop {
                let parameter = match self.advance() {
                    Token::Identifier(name) => name,
                    other => {
                        return Err(JsError::Syntax(format!(
                            "Expected object method parameter, found {other:?}"
                        )));
                    }
                };

                if parameters.contains(&parameter) {
                    return Err(JsError::Syntax(format!(
                        "Duplicate object method parameter: {parameter}"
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
                if *self.current() == Token::RightParen {
                    break;
                }
            }
        }

        self.consume(Token::RightParen)?;
        Ok(parameters)
    }

    fn object_literal(&mut self) -> Result<Expr, JsError> {
        let mut properties = Vec::new();

        while *self.current() != Token::RightBrace {
            if *self.current() == Token::Eof {
                return Err(JsError::Syntax("Unterminated object literal".into()));
            }

            let first = self.advance();

            let accessor_kind = match &first {
                Token::Identifier(name) if name == "get" => Some(true),
                Token::Identifier(name) if name == "set" => Some(false),
                _ => None,
            };

            let accessor_ahead = accessor_kind.is_some()
                && matches!(
                    self.tokens.get(self.position),
                    Some(Token::Identifier(_) | Token::String(_))
                )
                && self.tokens.get(self.position + 1) == Some(&Token::LeftParen);

            let property = if accessor_ahead {
                let key_token = self.advance();
                let (key, _) = Self::object_property_key(key_token)?;
                let parameters = self.object_method_parameters()?;
                let body = self.block_contents()?;

                if accessor_kind == Some(true) {
                    if !parameters.is_empty() {
                        return Err(JsError::Syntax("Getter must not have parameters".into()));
                    }
                    ObjectProperty::Getter(key, body)
                } else {
                    if parameters.len() != 1 {
                        return Err(JsError::Syntax(
                            "Setter must have exactly one parameter".into(),
                        ));
                    }
                    ObjectProperty::Setter(key, parameters[0].clone(), body)
                }
            } else {
                let (key, shorthand_allowed) = Self::object_property_key(first)?;

                match self.current() {
                    Token::Colon => {
                        self.advance();
                        ObjectProperty::Data(key, self.assignment()?)
                    }

                    Token::LeftParen => {
                        let parameters = self.object_method_parameters()?;
                        let body = self.block_contents()?;
                        ObjectProperty::Method(key, parameters, body)
                    }

                    Token::Comma | Token::RightBrace if shorthand_allowed => {
                        ObjectProperty::Data(key.clone(), Expr::Variable(key))
                    }

                    other => {
                        return Err(JsError::Syntax(format!(
                            "Expected colon, method parameters, or shorthand separator after object property name; found {other:?}"
                        )));
                    }
                }
            };

            properties.push(property);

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
                Expr::Spread(Box::new(self.assignment()?))
            } else {
                self.assignment()?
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
                if *self.current() == Token::RightParen {
                    break;
                }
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
                    Some(Token::Comma) => {
                        cursor += 1;
                        if self.tokens.get(cursor) == Some(&Token::RightParen) {
                            cursor += 1;
                            break;
                        }
                    }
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
                if *self.current() == Token::RightParen {
                    break;
                }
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
            Token::RegexLiteral(pattern, flags) => Ok(Expr::Regex(pattern, flags)),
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

                    if matches!(&expression, Expr::OptionalChain(..) | Expr::Group(..)) {
                        Ok(Expr::Group(Box::new(expression)))
                    } else {
                        Ok(expression)
                    }
                }
            }

            Token::LeftBrace => self.object_literal(),
            Token::LeftBracket => self.array_literal(),

            other => Err(JsError::Syntax(format!("Unexpected token: {other:?}"))),
        }
    }
}

fn append_chain_segment(expression: Expr, segment: ChainSegment) -> Expr {
    let (base, mut segments) = match expression {
        Expr::OptionalChain(base, segments) => (base, segments),
        other => (Box::new(other), Vec::new()),
    };

    segments.push(segment);
    Expr::OptionalChain(base, segments)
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
        Stmt::Label(_, body) => contains_module_level_return(body),
        Stmt::If(_, then_branch, else_branch) => {
            contains_module_level_return(then_branch)
                || else_branch
                    .as_deref()
                    .is_some_and(contains_module_level_return)
        }
        Stmt::While(_, body) | Stmt::DoWhile(body, _) => contains_module_level_return(body),
        Stmt::For(initializer, _, _, body) => {
            initializer
                .as_deref()
                .is_some_and(contains_module_level_return)
                || contains_module_level_return(body)
        }
        Stmt::ForIn(_, _, body) => contains_module_level_return(body),
        Stmt::Switch(_, cases) => cases
            .iter()
            .any(|(_, statements)| statements.iter().any(contains_module_level_return)),
        Stmt::Try(body, catch_clause, finally_body) => {
            contains_module_level_return(body)
                || catch_clause
                    .as_ref()
                    .is_some_and(|(_, body)| contains_module_level_return(body))
                || finally_body
                    .as_deref()
                    .is_some_and(contains_module_level_return)
        }
        // A function declaration establishes a new function boundary.
        Stmt::FunctionDeclaration(_, _, _) => false,
        // Return statements inside function expressions are also separate.
        Stmt::Empty
        | Stmt::Break(_)
        | Stmt::Expression(_)
        | Stmt::Declaration(_, _, _)
        | Stmt::VarDeclaration(_)
        | Stmt::Throw(_) => false,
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
    Break(Option<String>),
}

fn invalid_break_completion(label: Option<String>) -> JsError {
    JsError::Syntax(match label {
        Some(label) => format!("Undefined label: {label}"),
        None => "Illegal break statement".into(),
    })
}

enum AssignmentTarget {
    Binding(BindingView),
    Property(Value, String),
    GlobalObjectProperty(Rc<dyn HostObject>, String),
}

pub struct Runtime {
    globals: HashMap<String, BindingRef>,
    builtins: HashMap<String, BindingRef>,
    global_object: Option<Rc<dyn HostObject>>,
    global_object_bindings: std::collections::HashSet<String>,
    script_this: Option<Value>,
    // Local scopes are shared by binding cells when closures capture them.
    scopes: Vec<Scope>,
    // Index of the variable environment for each active function invocation.
    function_var_scope_indices: Vec<usize>,
    instruction_limit: usize,
    call_depth_limit: usize,
    scope_depth_limit: usize,
    binding_limit: usize,
    object_property_limit: usize,
    call_depth: usize,
    object_prototype: Value,
    regexp_prototype: Value,
}

/// Restricted access to the active runtime while a trusted host callback runs.
///
/// The context intentionally exposes function invocation rather than mutable
/// runtime internals. Nested calls consume the originating script's budget.
pub struct CallContext<'a> {
    runtime: &'a mut Runtime,
    budget: &'a mut usize,
}

fn regexp_from_arguments(
    arguments: &[Value],
    prototype: Option<Value>,
    array_prototype: Value,
) -> Result<Value, JsError> {
    let pattern = match arguments.first() {
        None | Some(Value::Undefined) => String::new(),
        Some(value) => value.to_js_string(),
    };

    let flags = match arguments.get(1) {
        None | Some(Value::Undefined) => String::new(),
        Some(value) => value.to_js_string(),
    };

    make_regexp_value_with_prototype(&pattern, &flags, prototype, array_prototype)
}

fn parse_js_number_string(input: &str) -> f64 {
    let value = input.trim();
    if value.is_empty() {
        return 0.0;
    }

    match value {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }

    let (radix, digits) = if let Some(value) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        (16_u32, value)
    } else if let Some(value) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        (2_u32, value)
    } else if let Some(value) = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
    {
        (8_u32, value)
    } else {
        return value.parse::<f64>().unwrap_or(f64::NAN);
    };

    if digits.is_empty() {
        return f64::NAN;
    }

    u128::from_str_radix(digits, radix)
        .map(|number| number as f64)
        .unwrap_or(f64::NAN)
}

fn number_from_arguments(arguments: &[Value]) -> Value {
    match arguments.first() {
        None => Value::Number(0.0),
        Some(Value::String(value)) => Value::Number(parse_js_number_string(value)),
        Some(value) => Value::Number(value.to_number()),
    }
}

fn number_to_radix_string(number: f64, radix: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

    if number.is_nan() {
        return "NaN".to_owned();
    }
    if number == f64::INFINITY {
        return "Infinity".to_owned();
    }
    if number == f64::NEG_INFINITY {
        return "-Infinity".to_owned();
    }
    if number == 0.0 {
        return "0".to_owned();
    }
    if radix == 10 {
        return Value::Number(number).to_js_string();
    }

    let negative = number.is_sign_negative();
    let mut integer = number.abs().floor();
    let mut fraction = number.abs() - integer;
    let base = radix as f64;

    let mut integer_digits = Vec::new();
    if integer == 0.0 {
        integer_digits.push('0');
    } else {
        for _ in 0..1100 {
            if integer < 1.0 {
                break;
            }

            let quotient = (integer / base).floor();
            let remainder = (integer - quotient * base).round().clamp(0.0, base - 1.0) as usize;

            integer_digits.push(DIGITS[remainder] as char);
            integer = quotient;
        }
    }

    integer_digits.reverse();

    let mut result = String::new();
    if negative {
        result.push('-');
    }
    result.extend(integer_digits);

    if fraction > 0.0 {
        result.push('.');
        for _ in 0..16 {
            fraction *= base;
            let digit = fraction.floor().clamp(0.0, base - 1.0) as usize;
            result.push(DIGITS[digit] as char);
            fraction -= digit as f64;

            if fraction.abs() < 1e-14 {
                break;
            }
        }

        while result.ends_with('0') {
            result.pop();
        }
        if result.ends_with('.') {
            result.pop();
        }
    }

    result
}

fn number_parse_int(arguments: &[Value]) -> Result<Value, JsError> {
    let input = arguments
        .first()
        .map(Value::to_js_string)
        .unwrap_or_else(|| "undefined".to_owned());
    let mut input = input.trim_start();

    let negative = if let Some(rest) = input.strip_prefix('-') {
        input = rest;
        true
    } else {
        if let Some(rest) = input.strip_prefix('+') {
            input = rest;
        }
        false
    };

    let requested_radix = arguments
        .get(1)
        .filter(|value| !matches!(value, Value::Undefined))
        .map(|value| value.to_number());

    let mut radix = requested_radix
        .filter(|value| value.is_finite())
        .map(|value| value.trunc() as i32)
        .unwrap_or(0);

    if !(2..=36).contains(&radix) && radix != 0 {
        return Ok(Value::Number(f64::NAN));
    }

    if (radix == 0 || radix == 16) && (input.starts_with("0x") || input.starts_with("0X")) {
        input = &input[2..];
        radix = 16;
    } else if radix == 0 {
        radix = 10;
    }

    let mut parsed = 0.0_f64;
    let mut digits_found = 0_usize;

    for character in input.chars() {
        let Some(digit) = character.to_digit(radix as u32) else {
            break;
        };
        parsed = parsed * radix as f64 + digit as f64;
        digits_found += 1;
    }

    if digits_found == 0 {
        return Ok(Value::Number(f64::NAN));
    }

    Ok(Value::Number(if negative { -parsed } else { parsed }))
}

fn number_parse_float(arguments: &[Value]) -> Result<Value, JsError> {
    let input = arguments
        .first()
        .map(Value::to_js_string)
        .unwrap_or_else(|| "undefined".to_owned());
    let input = input.trim_start();

    let ends = input
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(input.len()))
        .collect::<Vec<_>>();

    for end in ends.into_iter().rev() {
        if end == 0 {
            continue;
        }
        if let Ok(number) = input[..end].parse::<f64>() {
            return Ok(Value::Number(number));
        }
    }

    Ok(Value::Number(f64::NAN))
}

fn number_is_finite(arguments: &[Value]) -> Result<Value, JsError> {
    Ok(Value::Boolean(matches!(
        arguments.first(),
        Some(Value::Number(value)) if value.is_finite()
    )))
}

fn number_is_nan(arguments: &[Value]) -> Result<Value, JsError> {
    Ok(Value::Boolean(matches!(
        arguments.first(),
        Some(Value::Number(value)) if value.is_nan()
    )))
}

fn number_is_integer(arguments: &[Value]) -> Result<Value, JsError> {
    Ok(Value::Boolean(matches!(
        arguments.first(),
        Some(Value::Number(value)) if value.is_finite() && value.fract() == 0.0
    )))
}

fn number_is_safe_integer(arguments: &[Value]) -> Result<Value, JsError> {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

    Ok(Value::Boolean(matches!(
        arguments.first(),
        Some(Value::Number(value))
            if value.is_finite()
                && value.fract() == 0.0
                && value.abs() <= MAX_SAFE_INTEGER
    )))
}

fn math_unary_function(name: &'static str, operation: fn(f64) -> f64) -> Value {
    Value::native_function(name, move |arguments| {
        let value = arguments.first().map(Value::to_number).unwrap_or(f64::NAN);
        Ok(Value::Number(operation(value)))
    })
}

fn math_binary_function(name: &'static str, operation: fn(f64, f64) -> f64) -> Value {
    Value::native_function(name, move |arguments| {
        let left = arguments.first().map(Value::to_number).unwrap_or(f64::NAN);
        let right = arguments.get(1).map(Value::to_number).unwrap_or(f64::NAN);
        Ok(Value::Number(operation(left, right)))
    })
}

fn make_math_object(object_prototype: Value) -> Value {
    let mut properties = HashMap::new();

    // Each Runtime receives an independent pseudorandom state.
    let seed = (current_time_millis() as u64)
        .wrapping_add(0x9e37_79b9_7f4a_7c15)
        .max(1);
    let random_state = Rc::new(std::cell::Cell::new(seed));
    let state_for_calls = random_state.clone();

    properties.insert(
        "random".to_owned(),
        Value::native_function("random", move |_| {
            let mut state = state_for_calls.get();
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state_for_calls.set(state);

            let mantissa = state >> 11;
            Ok(Value::Number(mantissa as f64 / 9_007_199_254_740_992.0))
        }),
    );

    for (name, operation) in [
        ("abs", f64::abs as fn(f64) -> f64),
        ("acos", f64::acos),
        ("asin", f64::asin),
        ("atan", f64::atan),
        ("cbrt", f64::cbrt),
        ("ceil", f64::ceil),
        ("cos", f64::cos),
        ("cosh", f64::cosh),
        ("exp", f64::exp),
        ("exp2", f64::exp2),
        ("floor", f64::floor),
        ("log", f64::ln),
        ("log10", f64::log10),
        ("log2", f64::log2),
        ("sin", f64::sin),
        ("sinh", f64::sinh),
        ("sqrt", f64::sqrt),
        ("tan", f64::tan),
        ("tanh", f64::tanh),
        ("trunc", f64::trunc),
    ] {
        properties.insert(name.to_owned(), math_unary_function(name, operation));
    }

    for (name, operation) in [
        ("atan2", f64::atan2 as fn(f64, f64) -> f64),
        ("pow", f64::powf),
    ] {
        properties.insert(name.to_owned(), math_binary_function(name, operation));
    }

    properties.insert(
        "round".into(),
        Value::native_function("round", |arguments| {
            let value = arguments.first().map(Value::to_number).unwrap_or(f64::NAN);
            Ok(Value::Number((value + 0.5).floor()))
        }),
    );

    properties.insert(
        "sign".into(),
        Value::native_function("sign", |arguments| {
            let value = arguments.first().map(Value::to_number).unwrap_or(f64::NAN);

            let result = if value.is_nan() || value == 0.0 {
                value
            } else {
                value.signum()
            };

            Ok(Value::Number(result))
        }),
    );

    properties.insert(
        "max".into(),
        Value::native_function("max", |arguments| {
            if arguments.is_empty() {
                return Ok(Value::Number(f64::NEG_INFINITY));
            }

            let mut result = f64::NEG_INFINITY;
            for argument in arguments {
                let value = argument.to_number();
                if value.is_nan() {
                    return Ok(Value::Number(f64::NAN));
                }
                result = result.max(value);
            }

            Ok(Value::Number(result))
        }),
    );

    properties.insert(
        "min".into(),
        Value::native_function("min", |arguments| {
            if arguments.is_empty() {
                return Ok(Value::Number(f64::INFINITY));
            }

            let mut result = f64::INFINITY;
            for argument in arguments {
                let value = argument.to_number();
                if value.is_nan() {
                    return Ok(Value::Number(f64::NAN));
                }
                result = result.min(value);
            }

            Ok(Value::Number(result))
        }),
    );

    properties.insert(
        "hypot".into(),
        Value::native_function("hypot", |arguments| {
            let mut sum = 0.0;
            for argument in arguments {
                let value = argument.to_number();
                sum += value * value;
            }
            Ok(Value::Number(sum.sqrt()))
        }),
    );

    properties.insert(
        "imul".into(),
        Value::native_function("imul", |arguments| {
            let left = arguments.first().map(js_to_int32).unwrap_or(0);
            let right = arguments.get(1).map(js_to_int32).unwrap_or(0);
            Ok(Value::Number(left.wrapping_mul(right) as f64))
        }),
    );

    properties.insert(
        "clz32".into(),
        Value::native_function("clz32", |arguments| {
            let value = arguments.first().map(js_to_int32).unwrap_or(0) as u32;
            Ok(Value::Number(value.leading_zeros() as f64))
        }),
    );

    properties.insert(
        "fround".into(),
        Value::native_function("fround", |arguments| {
            let value = arguments.first().map(Value::to_number).unwrap_or(f64::NAN);
            Ok(Value::Number((value as f32) as f64))
        }),
    );

    for (name, value) in [
        ("E", std::f64::consts::E),
        ("LN10", std::f64::consts::LN_10),
        ("LN2", std::f64::consts::LN_2),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("PI", std::f64::consts::PI),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
        ("SQRT2", std::f64::consts::SQRT_2),
    ] {
        properties.insert(name.to_owned(), Value::Number(value));
    }

    Value::Object(Rc::new(RefCell::new(ObjectValue {
        properties,
        accessors: HashMap::new(),
        prototype: Some(object_prototype),
        frozen: std::cell::Cell::new(false),
        non_enumerable: HashSet::new(),
    })))
}

const MAX_URI_INPUT_BYTES: usize = 2 * 1024 * 1024;

fn uri_malformed_error() -> JsError {
    JsError::Thrown(make_error_value("URIError", "URI malformed".to_owned()))
}

fn uri_hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_uri_string(input: &str, component: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";

    let mut output = String::with_capacity(input.len());

    for &byte in input.as_bytes() {
        let ascii_alphanumeric = byte.is_ascii_alphanumeric();
        let common_unescaped = matches!(
            byte,
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        );
        let uri_reserved = !component
            && matches!(
                byte,
                b';' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b',' | b'#'
            );

        if ascii_alphanumeric || common_unescaped || uri_reserved {
            output.push(byte as char);
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }

    output
}

fn decode_uri_string(input: &str, component: bool) -> Result<String, JsError> {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] != b'%' {
            let character = input[index..]
                .chars()
                .next()
                .expect("index is within the input");
            output.push(character);
            index += character.len_utf8();
            continue;
        }

        // Decode a contiguous run of percent-encoded bytes together so
        // multibyte UTF-8 characters are validated as a complete sequence.
        let run_start = index;
        let mut decoded_bytes = Vec::new();

        while index < bytes.len() && bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(uri_malformed_error());
            }

            let high = uri_hex_value(bytes[index + 1]).ok_or_else(uri_malformed_error)?;
            let low = uri_hex_value(bytes[index + 2]).ok_or_else(uri_malformed_error)?;

            decoded_bytes.push((high << 4) | low);
            index += 3;
        }

        let decoded = String::from_utf8(decoded_bytes).map_err(|_| uri_malformed_error())?;

        // decodeURI preserves escapes for reserved URI delimiters.
        // decodeURIComponent decodes those characters as well.
        let mut decoded_byte_offset = 0;

        for character in decoded.chars() {
            let character_length = character.len_utf8();
            let reserved = !component
                && matches!(
                    character,
                    ';' | '/' | '?' | ':' | '@' | '&' | '=' | '+' | '$' | ',' | '#'
                );

            if reserved {
                let escape_start = run_start + decoded_byte_offset * 3;
                let escape_end = escape_start + 3;
                output.push_str(
                    std::str::from_utf8(&bytes[escape_start..escape_end])
                        .expect("percent escape is ASCII"),
                );
            } else {
                output.push(character);
            }

            decoded_byte_offset += character_length;
        }
    }

    Ok(output)
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

fn dynamic_function_from_arguments(
    arguments: &[Value],
    object_prototype: Value,
    function_prototype: Value,
) -> Result<Value, JsError> {
    let parameter_count = arguments.len().saturating_sub(1);
    if parameter_count > 255 {
        return Err(JsError::LimitExceeded("function parameters"));
    }

    let mut parameter_source = String::new();
    for (index, argument) in arguments[..parameter_count].iter().enumerate() {
        if index != 0 {
            parameter_source.push(',');
        }
        parameter_source.push_str(&argument.to_js_string());

        if parameter_source.len() > MAX_SOURCE_SIZE {
            return Err(JsError::LimitExceeded("source size"));
        }
    }

    let body_source = arguments
        .last()
        .map(Value::to_js_string)
        .unwrap_or_default();

    let source_length = parameter_source
        .len()
        .saturating_add(body_source.len())
        .saturating_add(64);
    if source_length > MAX_SOURCE_SIZE {
        return Err(JsError::LimitExceeded("source size"));
    }

    let source = format!("function anonymous({parameter_source}) {{\n{body_source}\n}}");

    let tokens = tokenize(&source)?;
    let mut parser = Parser {
        tokens,
        position: 0,
    };
    let statements = parser.parse_program()?;

    let (name, parameters, body) = match statements.as_slice() {
        [Stmt::FunctionDeclaration(name, parameters, body)] => {
            (name.clone(), parameters.clone(), body.clone())
        }
        _ => {
            return Err(JsError::Syntax("Invalid Function constructor body".into()));
        }
    };

    let trimmed_body = body_source.trim_start();
    let strict_body =
        trimmed_body.starts_with("\"use strict\"") || trimmed_body.starts_with("'use strict'");

    // Function constructor bodies do not capture the caller's local scopes.
    let mut function = FunctionValue::new(name, parameters, body, Vec::new(), object_prototype);

    *function.object_prototype.borrow_mut() = Some(function_prototype);
    function.global_this_on_undefined = !strict_body;

    Ok(Value::Function(Rc::new(function)))
}

impl Runtime {
    pub fn new() -> Self {
        let mut object_prototype_properties = HashMap::new();

        for (name, kind) in [
            (
                "hasOwnProperty",
                NativeFunctionKind::ObjectPrototypeHasOwnProperty,
            ),
            (
                "isPrototypeOf",
                NativeFunctionKind::ObjectPrototypeIsPrototypeOf,
            ),
            (
                "propertyIsEnumerable",
                NativeFunctionKind::ObjectPrototypePropertyIsEnumerable,
            ),
        ] {
            object_prototype_properties.insert(
                name.to_owned(),
                Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: name.to_owned(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind,
                    object_prototype: RefCell::new(None),
                })),
            );
        }

        let object_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: object_prototype_properties,
            accessors: HashMap::new(),
            prototype: None,
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from([
                "hasOwnProperty".to_owned(),
                "isPrototypeOf".to_owned(),
                "propertyIsEnumerable".to_owned(),
            ]),
        })));

        let mut runtime = Self {
            globals: HashMap::new(),
            builtins: HashMap::new(),
            global_object: None,
            global_object_bindings: std::collections::HashSet::new(),
            script_this: None,
            scopes: Vec::new(),
            function_var_scope_indices: Vec::new(),
            instruction_limit: 100_000,
            call_depth_limit: 128,
            scope_depth_limit: 256,
            binding_limit: 100_000,
            object_property_limit: 10_000,
            call_depth: 0,
            object_prototype: object_prototype.clone(),
            regexp_prototype: Value::Undefined,
        };

        for (name, value) in [
            ("Infinity", Value::Number(f64::INFINITY)),
            ("NaN", Value::Number(f64::NAN)),
            (
                "isFinite",
                Value::native_function("isFinite", number_is_finite),
            ),
            ("isNaN", Value::native_function("isNaN", number_is_nan)),
        ] {
            runtime.builtins.insert(
                name.to_owned(),
                Rc::new(RefCell::new(Binding {
                    value,
                    constant: true,
                    initialized: true,
                })),
            );
        }

        let make_function_prototype_method = |name: &str, kind: NativeFunctionKind| {
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: name.to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind,
                object_prototype: RefCell::new(None),
            }))
        };

        let function_prototype_call =
            make_function_prototype_method("call", NativeFunctionKind::FunctionPrototypeCall);
        let function_prototype_apply =
            make_function_prototype_method("apply", NativeFunctionKind::FunctionPrototypeApply);
        let function_prototype_bind =
            make_function_prototype_method("bind", NativeFunctionKind::FunctionPrototypeBind);
        let function_prototype_to_string = make_function_prototype_method(
            "toString",
            NativeFunctionKind::FunctionPrototypeToString,
        );

        let function_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                ("call".to_owned(), function_prototype_call.clone()),
                ("apply".to_owned(), function_prototype_apply.clone()),
                ("bind".to_owned(), function_prototype_bind.clone()),
                ("toString".to_owned(), function_prototype_to_string.clone()),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from([
                "call".to_owned(),
                "apply".to_owned(),
                "bind".to_owned(),
                "toString".to_owned(),
                "constructor".to_owned(),
            ]),
        })));

        // These native methods are themselves callable Function objects.
        for method in [
            &function_prototype_call,
            &function_prototype_apply,
            &function_prototype_bind,
            &function_prototype_to_string,
        ] {
            if let Value::NativeFunction(function) = method {
                *function.object_prototype.borrow_mut() = Some(function_prototype.clone());
            }
        }

        let object_prototype_for_constructor = object_prototype.clone();
        let function_prototype_for_constructor = function_prototype.clone();

        let function_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Function".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), function_prototype.clone()),
                ("length".to_owned(), Value::Number(1.0)),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "length".to_owned(),
            ])),
            kind: NativeFunctionKind::HostConstructor(Rc::new(move |arguments| {
                dynamic_function_from_arguments(
                    arguments,
                    object_prototype_for_constructor.clone(),
                    function_prototype_for_constructor.clone(),
                )
            })),
            object_prototype: RefCell::new(Some(function_prototype.clone())),
        }));

        if let Value::Object(prototype) = &function_prototype {
            prototype
                .borrow_mut()
                .properties
                .insert("constructor".to_owned(), function_constructor.clone());
        }

        runtime.builtins.insert(
            "Function".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: function_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let regexp_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                (
                    "exec".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "exec".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::RegExpPrototypeExec,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "test".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "test".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::RegExpPrototypeTest,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                ("constructor".to_owned(), Value::Undefined),
            ]),
            accessors: HashMap::new(),
            prototype: Some(runtime.object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from([
                "exec".to_owned(),
                "test".to_owned(),
                "constructor".to_owned(),
            ]),
        })));

        let regexp_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "RegExp".to_owned(),
            properties: RefCell::new(HashMap::from([(
                "prototype".to_owned(),
                regexp_prototype.clone(),
            )])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from(["prototype".to_owned()])),
            kind: NativeFunctionKind::RegExpConstructor,
            object_prototype: RefCell::new(None),
        }));

        if let Value::Object(prototype) = &regexp_prototype {
            prototype
                .borrow_mut()
                .properties
                .insert("constructor".to_owned(), regexp_constructor.clone());
        }
        runtime.regexp_prototype = regexp_prototype;

        runtime.builtins.insert(
            "RegExp".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: regexp_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let date_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Date".to_owned(),
            properties: RefCell::new(HashMap::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::HostConstructor(Rc::new(|arguments: &[Value]| {
                let timestamp_ms = match arguments.first() {
                    None => Some(current_time_millis()),
                    Some(Value::Undefined) => None,
                    Some(Value::Null) => Some(0),
                    Some(value) => date_time_clip(value.to_number()),
                };

                Ok(Value::HostObject(Rc::new(DateHostObject { timestamp_ms })))
            })),
            object_prototype: RefCell::new(None),
        }));

        runtime.builtins.insert(
            "Date".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: date_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let error_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                ("name".to_owned(), Value::String("Error".to_owned())),
                ("message".to_owned(), Value::String(String::new())),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::new(),
        })));
        let instance_prototype = error_prototype.clone();

        let error_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Error".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), error_prototype.clone()),
                ("length".to_owned(), Value::Number(1.0)),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "length".to_owned(),
            ])),
            kind: NativeFunctionKind::HostConstructor(Rc::new(move |arguments: &[Value]| {
                let message = match arguments.first() {
                    None | Some(Value::Undefined) => String::new(),
                    Some(value) => value.to_js_string(),
                };
                Ok(make_error_value_with_prototype(
                    "Error",
                    message,
                    Some(instance_prototype.clone()),
                ))
            })),
            object_prototype: RefCell::new(None),
        }));

        if let Value::Object(prototype) = &error_prototype {
            let mut prototype = prototype.borrow_mut();
            prototype
                .properties
                .insert("constructor".to_owned(), error_constructor.clone());
            prototype.non_enumerable.insert("constructor".to_owned());
        }

        runtime.builtins.insert(
            "Error".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: error_constructor,
                constant: true,
                initialized: true,
            })),
        );

        for name in [
            "EvalError",
            "RangeError",
            "ReferenceError",
            "SyntaxError",
            "TypeError",
            "URIError",
        ] {
            let constructor = make_error_constructor(name, error_prototype.clone());
            runtime.builtins.insert(
                name.to_owned(),
                Rc::new(RefCell::new(Binding {
                    value: constructor,
                    constant: true,
                    initialized: true,
                })),
            );
        }

        let string_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                (
                    "toString".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "toString".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::StringPrototypeToString,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "valueOf".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "valueOf".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::StringPrototypeToString,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "match".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "match".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::StringPrototypeMatch,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "slice".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "slice".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::StringPrototypeSlice,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "substring".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "substring".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::StringPrototypeSubstring,
                        object_prototype: RefCell::new(None),
                    })),
                ),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from([
                "toString".to_owned(),
                "valueOf".to_owned(),
                "match".to_owned(),
                "slice".to_owned(),
                "substring".to_owned(),
            ]),
        })));

        let string_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "String".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), string_prototype),
                (
                    "fromCharCode".to_owned(),
                    Value::native_function("fromCharCode", |arguments| {
                        let units = arguments
                            .iter()
                            .map(|value| {
                                let number = value.to_number();
                                if !number.is_finite() || number == 0.0 {
                                    0_u16
                                } else {
                                    number.trunc().rem_euclid(65_536.0) as u16
                                }
                            })
                            .collect::<Vec<_>>();
                        Ok(Value::String(std::string::String::from_utf16_lossy(&units)))
                    }),
                ),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::Host(Rc::new(|arguments| {
                Ok(Value::String(
                    arguments
                        .first()
                        .map(Value::to_js_string)
                        .unwrap_or_default(),
                ))
            })),
            object_prototype: RefCell::new(None),
        }));

        runtime.builtins.insert(
            "String".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: string_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let number_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                (
                    "toString".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "toString".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::NumberPrototypeToString,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "valueOf".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "valueOf".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::NumberPrototypeValueOf,
                        object_prototype: RefCell::new(None),
                    })),
                ),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from(["toString".to_owned(), "valueOf".to_owned()]),
        })));

        let number_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Number".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), number_prototype),
                ("EPSILON".to_owned(), Value::Number(f64::EPSILON)),
                ("MAX_VALUE".to_owned(), Value::Number(f64::MAX)),
                ("MIN_VALUE".to_owned(), Value::Number(f64::from_bits(1))),
                (
                    "MAX_SAFE_INTEGER".to_owned(),
                    Value::Number(9_007_199_254_740_991.0),
                ),
                (
                    "MIN_SAFE_INTEGER".to_owned(),
                    Value::Number(-9_007_199_254_740_991.0),
                ),
                ("NaN".to_owned(), Value::Number(f64::NAN)),
                ("POSITIVE_INFINITY".to_owned(), Value::Number(f64::INFINITY)),
                (
                    "NEGATIVE_INFINITY".to_owned(),
                    Value::Number(f64::NEG_INFINITY),
                ),
                (
                    "isFinite".to_owned(),
                    Value::native_function("isFinite", number_is_finite),
                ),
                (
                    "isNaN".to_owned(),
                    Value::native_function("isNaN", number_is_nan),
                ),
                (
                    "isInteger".to_owned(),
                    Value::native_function("isInteger", number_is_integer),
                ),
                (
                    "isSafeInteger".to_owned(),
                    Value::native_function("isSafeInteger", number_is_safe_integer),
                ),
                (
                    "parseInt".to_owned(),
                    Value::native_function("parseInt", number_parse_int),
                ),
                (
                    "parseFloat".to_owned(),
                    Value::native_function("parseFloat", number_parse_float),
                ),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::NumberConstructor,
            object_prototype: RefCell::new(None),
        }));

        runtime.builtins.insert(
            "Number".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: number_constructor,
                constant: true,
                initialized: true,
            })),
        );

        runtime.builtins.insert(
            "parseInt".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: Value::native_function("parseInt", number_parse_int),
                constant: true,
                initialized: true,
            })),
        );

        runtime.builtins.insert(
            "parseFloat".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: Value::native_function("parseFloat", number_parse_float),
                constant: true,
                initialized: true,
            })),
        );

        runtime.builtins.insert(
            "Math".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: make_math_object(object_prototype.clone()),
                constant: true,
                initialized: true,
            })),
        );

        let mut array_prototype_properties = HashMap::new();
        array_prototype_properties.insert(
            "entries".to_owned(),
            Value::native_function("entries", |_| Ok(Value::Undefined)),
        );
        array_prototype_properties.insert(
            "shift".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "shift".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeShift,
                object_prototype: RefCell::new(None),
            })),
        );
        array_prototype_properties.insert(
            "splice".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "splice".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeSplice,
                object_prototype: RefCell::new(None),
            })),
        );
        array_prototype_properties.insert(
            "indexOf".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "indexOf".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeIndexOf,
                object_prototype: RefCell::new(None),
            })),
        );
        array_prototype_properties.insert(
            "includes".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "includes".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeIncludes,
                object_prototype: RefCell::new(None),
            })),
        );
        array_prototype_properties.insert(
            "slice".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "slice".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeSlice,
                object_prototype: RefCell::new(None),
            })),
        );
        array_prototype_properties.insert(
            "concat".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "concat".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeConcat,
                object_prototype: RefCell::new(None),
            })),
        );
        array_prototype_properties.insert(
            "forEach".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "forEach".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeForEach,
                object_prototype: RefCell::new(None),
            })),
        );

        array_prototype_properties.insert(
            "filter".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "filter".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeFilter,
                object_prototype: RefCell::new(None),
            })),
        );

        array_prototype_properties.insert(
            "map".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "map".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeMap,
                object_prototype: RefCell::new(None),
            })),
        );

        array_prototype_properties.insert(
            "sort".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "sort".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeSort,
                object_prototype: RefCell::new(None),
            })),
        );

        array_prototype_properties.insert(
            "join".to_owned(),
            Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "join".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ArrayPrototypeJoin,
                object_prototype: RefCell::new(None),
            })),
        );

        let array_prototype = Rc::new(RefCell::new(Value::Object(Rc::new(RefCell::new(
            ObjectValue {
                properties: array_prototype_properties,
                accessors: HashMap::new(),
                prototype: Some(object_prototype.clone()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: HashSet::from([
                    "entries".to_owned(),
                    "join".to_owned(),
                    "shift".to_owned(),
                    "splice".to_owned(),
                    "indexOf".to_owned(),
                    "includes".to_owned(),
                    "slice".to_owned(),
                    "concat".to_owned(),
                    "forEach".to_owned(),
                    "map".to_owned(),
                    "filter".to_owned(),
                    "sort".to_owned(),
                ]),
            },
        )))));

        let array_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Array".to_owned(),
            properties: RefCell::new(HashMap::from([(
                "isArray".to_owned(),
                Value::native_function("isArray", |arguments| {
                    Ok(Value::Boolean(matches!(
                        arguments.first(),
                        Some(Value::Array(_))
                    )))
                }),
            )])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from(["isArray".to_owned()])),
            kind: NativeFunctionKind::ArrayConstructor(array_prototype),
            object_prototype: RefCell::new(None),
        }));

        runtime.builtins.insert(
            "Array".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: array_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let json_object = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                (
                    "parse".to_owned(),
                    Value::native_function_with_context("parse", |arguments, context| {
                        context.runtime.json_parse(arguments, context.budget)
                    }),
                ),
                (
                    "stringify".to_owned(),
                    Value::native_function_with_context("stringify", |arguments, context| {
                        context.runtime.json_stringify(arguments, context.budget)
                    }),
                ),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from(["parse".to_owned(), "stringify".to_owned()]),
        })));

        runtime.builtins.insert(
            "JSON".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: json_object,
                constant: true,
                initialized: true,
            })),
        );

        let array_buffer_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([(
                "slice".to_owned(),
                Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "slice".to_owned(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::ArrayBufferPrototypeSlice,
                    object_prototype: RefCell::new(None),
                })),
            )]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from(["slice".to_owned(), "constructor".to_owned()]),
        })));

        let array_buffer_is_view = Value::native_function("isView", |arguments| {
            let is_view = arguments.first().is_some_and(|value| {
                matches!(
                    value,
                    Value::HostObject(host)
                        if host.as_any().is::<Uint8ArrayHostObject>()
                            || host.as_any().is::<Uint32ArrayHostObject>()
                            || host.as_any().is::<Float32ArrayHostObject>()
                            || host.as_any().is::<Float64ArrayHostObject>()
                )
            });
            Ok(Value::Boolean(is_view))
        });

        let array_buffer_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "ArrayBuffer".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), array_buffer_prototype.clone()),
                ("isView".to_owned(), array_buffer_is_view),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "isView".to_owned(),
            ])),
            kind: NativeFunctionKind::HostConstructor(Rc::new(array_buffer_from_arguments)),
            object_prototype: RefCell::new(None),
        }));

        if let Value::Object(prototype) = &array_buffer_prototype {
            prototype
                .borrow_mut()
                .properties
                .insert("constructor".to_owned(), array_buffer_constructor.clone());
        }

        runtime.builtins.insert(
            "ArrayBuffer".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: array_buffer_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let data_view_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                (
                    "getInt8".to_owned(),
                    data_view_prototype_method(
                        "getInt8",
                        NativeFunctionKind::DataViewGet(DataViewElementKind::Int8),
                    ),
                ),
                (
                    "getUint8".to_owned(),
                    data_view_prototype_method(
                        "getUint8",
                        NativeFunctionKind::DataViewGet(DataViewElementKind::Uint8),
                    ),
                ),
                (
                    "getInt16".to_owned(),
                    data_view_prototype_method(
                        "getInt16",
                        NativeFunctionKind::DataViewGet(DataViewElementKind::Int16),
                    ),
                ),
                (
                    "getUint16".to_owned(),
                    data_view_prototype_method(
                        "getUint16",
                        NativeFunctionKind::DataViewGet(DataViewElementKind::Uint16),
                    ),
                ),
                (
                    "getInt32".to_owned(),
                    data_view_prototype_method(
                        "getInt32",
                        NativeFunctionKind::DataViewGet(DataViewElementKind::Int32),
                    ),
                ),
                (
                    "getUint32".to_owned(),
                    data_view_prototype_method(
                        "getUint32",
                        NativeFunctionKind::DataViewGet(DataViewElementKind::Uint32),
                    ),
                ),
                (
                    "getFloat32".to_owned(),
                    data_view_prototype_method(
                        "getFloat32",
                        NativeFunctionKind::DataViewGet(DataViewElementKind::Float32),
                    ),
                ),
                (
                    "getFloat64".to_owned(),
                    data_view_prototype_method(
                        "getFloat64",
                        NativeFunctionKind::DataViewGet(DataViewElementKind::Float64),
                    ),
                ),
                (
                    "setInt8".to_owned(),
                    data_view_prototype_method(
                        "setInt8",
                        NativeFunctionKind::DataViewSet(DataViewElementKind::Int8),
                    ),
                ),
                (
                    "setUint8".to_owned(),
                    data_view_prototype_method(
                        "setUint8",
                        NativeFunctionKind::DataViewSet(DataViewElementKind::Uint8),
                    ),
                ),
                (
                    "setInt16".to_owned(),
                    data_view_prototype_method(
                        "setInt16",
                        NativeFunctionKind::DataViewSet(DataViewElementKind::Int16),
                    ),
                ),
                (
                    "setUint16".to_owned(),
                    data_view_prototype_method(
                        "setUint16",
                        NativeFunctionKind::DataViewSet(DataViewElementKind::Uint16),
                    ),
                ),
                (
                    "setInt32".to_owned(),
                    data_view_prototype_method(
                        "setInt32",
                        NativeFunctionKind::DataViewSet(DataViewElementKind::Int32),
                    ),
                ),
                (
                    "setUint32".to_owned(),
                    data_view_prototype_method(
                        "setUint32",
                        NativeFunctionKind::DataViewSet(DataViewElementKind::Uint32),
                    ),
                ),
                (
                    "setFloat32".to_owned(),
                    data_view_prototype_method(
                        "setFloat32",
                        NativeFunctionKind::DataViewSet(DataViewElementKind::Float32),
                    ),
                ),
                (
                    "setFloat64".to_owned(),
                    data_view_prototype_method(
                        "setFloat64",
                        NativeFunctionKind::DataViewSet(DataViewElementKind::Float64),
                    ),
                ),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from([
                "getInt8".to_owned(),
                "getUint8".to_owned(),
                "getInt16".to_owned(),
                "getUint16".to_owned(),
                "getInt32".to_owned(),
                "getUint32".to_owned(),
                "getFloat32".to_owned(),
                "getFloat64".to_owned(),
                "setInt8".to_owned(),
                "setUint8".to_owned(),
                "setInt16".to_owned(),
                "setUint16".to_owned(),
                "setInt32".to_owned(),
                "setUint32".to_owned(),
                "setFloat32".to_owned(),
                "setFloat64".to_owned(),
                "constructor".to_owned(),
            ]),
        })));

        let data_view_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "DataView".to_owned(),
            properties: RefCell::new(HashMap::from([(
                "prototype".to_owned(),
                data_view_prototype.clone(),
            )])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from(["prototype".to_owned()])),
            kind: NativeFunctionKind::HostConstructor(Rc::new(data_view_from_arguments)),
            object_prototype: RefCell::new(None),
        }));

        if let Value::Object(prototype) = &data_view_prototype {
            prototype
                .borrow_mut()
                .properties
                .insert("constructor".to_owned(), data_view_constructor.clone());
        }

        runtime.builtins.insert(
            "DataView".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: data_view_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let uint8_array_prototype = Rc::new(RefCell::new(Value::Object(Rc::new(RefCell::new(
            ObjectValue {
                properties: HashMap::from([
                    (
                        "slice".to_owned(),
                        Value::NativeFunction(Rc::new(NativeFunctionValue {
                            name: "slice".to_owned(),
                            properties: RefCell::new(HashMap::new()),
                            frozen: std::cell::Cell::new(false),
                            non_enumerable: RefCell::new(HashSet::new()),
                            kind: NativeFunctionKind::Uint8ArrayPrototypeSlice,
                            object_prototype: RefCell::new(None),
                        })),
                    ),
                    (
                        "set".to_owned(),
                        typed_array_prototype_method("set", NativeFunctionKind::TypedArraySet),
                    ),
                    (
                        "subarray".to_owned(),
                        typed_array_prototype_method(
                            "subarray",
                            NativeFunctionKind::TypedArraySubarray,
                        ),
                    ),
                    ("BYTES_PER_ELEMENT".to_owned(), Value::Number(1.0)),
                ]),
                accessors: HashMap::new(),
                prototype: Some(object_prototype.clone()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: HashSet::from([
                    "slice".to_owned(),
                    "BYTES_PER_ELEMENT".to_owned(),
                    "set".to_owned(),
                    "subarray".to_owned(),
                ]),
            },
        )))));

        let uint8_array_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Uint8Array".to_owned(),
            properties: RefCell::new(HashMap::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::Uint8ArrayConstructor(uint8_array_prototype),
            object_prototype: RefCell::new(None),
        }));

        runtime.builtins.insert(
            "Uint8Array".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: uint8_array_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let uint32_array_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                (
                    "slice".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "slice".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::Uint32ArrayPrototypeSlice,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "set".to_owned(),
                    typed_array_prototype_method("set", NativeFunctionKind::TypedArraySet),
                ),
                (
                    "subarray".to_owned(),
                    typed_array_prototype_method(
                        "subarray",
                        NativeFunctionKind::TypedArraySubarray,
                    ),
                ),
                ("BYTES_PER_ELEMENT".to_owned(), Value::Number(4.0)),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from([
                "slice".to_owned(),
                "BYTES_PER_ELEMENT".to_owned(),
                "set".to_owned(),
                "subarray".to_owned(),
            ]),
        })));

        let uint32_prototype_for_constructor = uint32_array_prototype.clone();
        let array_buffer_prototype_for_constructor = array_buffer_prototype.clone();

        let uint32_array_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Uint32Array".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), uint32_array_prototype.clone()),
                ("BYTES_PER_ELEMENT".to_owned(), Value::Number(4.0)),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "BYTES_PER_ELEMENT".to_owned(),
            ])),
            kind: NativeFunctionKind::HostConstructor(Rc::new(move |arguments| {
                uint32_array_from_arguments(
                    arguments,
                    uint32_prototype_for_constructor.clone(),
                    Some(array_buffer_prototype_for_constructor.clone()),
                )
            })),
            object_prototype: RefCell::new(None),
        }));

        if let Value::Object(prototype) = &uint32_array_prototype {
            prototype
                .borrow_mut()
                .properties
                .insert("constructor".to_owned(), uint32_array_constructor.clone());
        }

        runtime.builtins.insert(
            "Uint32Array".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: uint32_array_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let float32_array_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                (
                    "slice".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "slice".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::Float32ArrayPrototypeSlice,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "set".to_owned(),
                    typed_array_prototype_method("set", NativeFunctionKind::TypedArraySet),
                ),
                (
                    "subarray".to_owned(),
                    typed_array_prototype_method(
                        "subarray",
                        NativeFunctionKind::TypedArraySubarray,
                    ),
                ),
                ("BYTES_PER_ELEMENT".to_owned(), Value::Number(4.0)),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from([
                "slice".to_owned(),
                "BYTES_PER_ELEMENT".to_owned(),
                "set".to_owned(),
                "subarray".to_owned(),
            ]),
        })));

        let float32_prototype_for_constructor = float32_array_prototype.clone();
        let array_buffer_prototype_for_float32 = array_buffer_prototype.clone();

        let float32_array_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Float32Array".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), float32_array_prototype.clone()),
                ("BYTES_PER_ELEMENT".to_owned(), Value::Number(4.0)),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "BYTES_PER_ELEMENT".to_owned(),
            ])),
            kind: NativeFunctionKind::HostConstructor(Rc::new(move |arguments| {
                float32_array_from_arguments(
                    arguments,
                    float32_prototype_for_constructor.clone(),
                    Some(array_buffer_prototype_for_float32.clone()),
                )
            })),
            object_prototype: RefCell::new(None),
        }));

        if let Value::Object(prototype) = &float32_array_prototype {
            prototype
                .borrow_mut()
                .properties
                .insert("constructor".to_owned(), float32_array_constructor.clone());
        }

        runtime.builtins.insert(
            "Float32Array".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: float32_array_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let float64_array_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([
                (
                    "slice".to_owned(),
                    Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "slice".to_owned(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::Float64ArrayPrototypeSlice,
                        object_prototype: RefCell::new(None),
                    })),
                ),
                (
                    "set".to_owned(),
                    typed_array_prototype_method("set", NativeFunctionKind::TypedArraySet),
                ),
                (
                    "subarray".to_owned(),
                    typed_array_prototype_method(
                        "subarray",
                        NativeFunctionKind::TypedArraySubarray,
                    ),
                ),
                ("BYTES_PER_ELEMENT".to_owned(), Value::Number(8.0)),
            ]),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::from([
                "slice".to_owned(),
                "BYTES_PER_ELEMENT".to_owned(),
                "set".to_owned(),
                "subarray".to_owned(),
            ]),
        })));

        let float64_prototype_for_constructor = float64_array_prototype.clone();
        let array_buffer_prototype_for_float64 = array_buffer_prototype.clone();

        let float64_array_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Float64Array".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), float64_array_prototype.clone()),
                ("BYTES_PER_ELEMENT".to_owned(), Value::Number(8.0)),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "BYTES_PER_ELEMENT".to_owned(),
            ])),
            kind: NativeFunctionKind::HostConstructor(Rc::new(move |arguments| {
                float64_array_from_arguments(
                    arguments,
                    float64_prototype_for_constructor.clone(),
                    Some(array_buffer_prototype_for_float64.clone()),
                )
            })),
            object_prototype: RefCell::new(None),
        }));

        if let Value::Object(prototype) = &float64_array_prototype {
            prototype
                .borrow_mut()
                .properties
                .insert("constructor".to_owned(), float64_array_constructor.clone());
        }

        runtime.builtins.insert(
            "Float64Array".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: float64_array_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let set_prototype = Rc::new(RefCell::new(Value::Object(Rc::new(RefCell::new(
            ObjectValue {
                properties: HashMap::from([
                    (
                        "add".to_owned(),
                        set_prototype_method("add", NativeFunctionKind::SetPrototypeAdd, 1.0),
                    ),
                    (
                        "has".to_owned(),
                        set_prototype_method("has", NativeFunctionKind::SetPrototypeHas, 1.0),
                    ),
                    (
                        "delete".to_owned(),
                        set_prototype_method("delete", NativeFunctionKind::SetPrototypeDelete, 1.0),
                    ),
                    (
                        "clear".to_owned(),
                        set_prototype_method("clear", NativeFunctionKind::SetPrototypeClear, 0.0),
                    ),
                    (
                        "forEach".to_owned(),
                        set_prototype_method(
                            "forEach",
                            NativeFunctionKind::SetPrototypeForEach,
                            1.0,
                        ),
                    ),
                ]),
                accessors: HashMap::new(),
                prototype: Some(object_prototype.clone()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: HashSet::from([
                    "add".to_owned(),
                    "has".to_owned(),
                    "delete".to_owned(),
                    "clear".to_owned(),
                    "forEach".to_owned(),
                ]),
            },
        )))));

        let set_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Set".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), set_prototype.borrow().clone()),
                ("length".to_owned(), Value::Number(0.0)),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "length".to_owned(),
            ])),
            object_prototype: RefCell::new(None),
            kind: NativeFunctionKind::SetConstructor(set_prototype.clone()),
        }));

        if let Value::Object(prototype_object) = set_prototype.borrow().clone() {
            let mut prototype_object = prototype_object.borrow_mut();
            prototype_object
                .properties
                .insert("constructor".to_owned(), set_constructor.clone());
            prototype_object
                .non_enumerable
                .insert("constructor".to_owned());
        }

        runtime.builtins.insert(
            "Set".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: set_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let map_prototype = Rc::new(RefCell::new(Value::Object(Rc::new(RefCell::new(
            ObjectValue {
                properties: HashMap::from([
                    (
                        "set".to_owned(),
                        set_prototype_method("set", NativeFunctionKind::MapPrototypeSet, 2.0),
                    ),
                    (
                        "get".to_owned(),
                        set_prototype_method("get", NativeFunctionKind::MapPrototypeGet, 1.0),
                    ),
                    (
                        "has".to_owned(),
                        set_prototype_method("has", NativeFunctionKind::MapPrototypeHas, 1.0),
                    ),
                    (
                        "delete".to_owned(),
                        set_prototype_method("delete", NativeFunctionKind::MapPrototypeDelete, 1.0),
                    ),
                    (
                        "clear".to_owned(),
                        set_prototype_method("clear", NativeFunctionKind::MapPrototypeClear, 0.0),
                    ),
                    (
                        "forEach".to_owned(),
                        set_prototype_method(
                            "forEach",
                            NativeFunctionKind::MapPrototypeForEach,
                            1.0,
                        ),
                    ),
                ]),
                accessors: HashMap::new(),
                prototype: Some(object_prototype.clone()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: HashSet::from([
                    "set".to_owned(),
                    "get".to_owned(),
                    "has".to_owned(),
                    "delete".to_owned(),
                    "clear".to_owned(),
                    "forEach".to_owned(),
                ]),
            },
        )))));
        let map_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Map".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), map_prototype.borrow().clone()),
                ("length".to_owned(), Value::Number(0.0)),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "length".to_owned(),
            ])),
            object_prototype: RefCell::new(None),
            kind: NativeFunctionKind::MapConstructor(map_prototype.clone()),
        }));
        if let Value::Object(object) = map_prototype.borrow().clone() {
            let mut object = object.borrow_mut();
            object
                .properties
                .insert("constructor".to_owned(), map_constructor.clone());
            object.non_enumerable.insert("constructor".to_owned());
        }
        runtime.builtins.insert(
            "Map".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: map_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let weak_map_prototype = Rc::new(RefCell::new(Value::Object(Rc::new(RefCell::new(
            ObjectValue {
                properties: HashMap::from([
                    (
                        "set".to_owned(),
                        set_prototype_method("set", NativeFunctionKind::WeakMapPrototypeSet, 2.0),
                    ),
                    (
                        "get".to_owned(),
                        set_prototype_method("get", NativeFunctionKind::WeakMapPrototypeGet, 1.0),
                    ),
                    (
                        "has".to_owned(),
                        set_prototype_method("has", NativeFunctionKind::WeakMapPrototypeHas, 1.0),
                    ),
                    (
                        "delete".to_owned(),
                        set_prototype_method(
                            "delete",
                            NativeFunctionKind::WeakMapPrototypeDelete,
                            1.0,
                        ),
                    ),
                ]),
                accessors: HashMap::new(),
                prototype: Some(object_prototype.clone()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: HashSet::from([
                    "set".to_owned(),
                    "get".to_owned(),
                    "has".to_owned(),
                    "delete".to_owned(),
                ]),
            },
        )))));
        let weak_map_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "WeakMap".to_owned(),
            properties: RefCell::new(HashMap::from([
                ("prototype".to_owned(), weak_map_prototype.borrow().clone()),
                ("length".to_owned(), Value::Number(0.0)),
            ])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::from([
                "prototype".to_owned(),
                "length".to_owned(),
            ])),
            object_prototype: RefCell::new(None),
            kind: NativeFunctionKind::WeakMapConstructor(weak_map_prototype.clone()),
        }));
        if let Value::Object(object) = weak_map_prototype.borrow().clone() {
            let mut object = object.borrow_mut();
            object
                .properties
                .insert("constructor".to_owned(), weak_map_constructor.clone());
            object.non_enumerable.insert("constructor".to_owned());
        }
        runtime.builtins.insert(
            "WeakMap".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: weak_map_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let object_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Object".to_owned(),
            properties: RefCell::new(HashMap::from([(
                "prototype".to_owned(),
                object_prototype.clone(),
            )])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::ObjectConstructor,
            object_prototype: RefCell::new(None),
        }));

        runtime.builtins.insert(
            "Object".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: object_constructor,
                constant: true,
                initialized: true,
            })),
        );

        let promise_prototype = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::new(),
            accessors: HashMap::new(),
            prototype: Some(object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::new(),
        })));

        let promise_constructor = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: "Promise".to_owned(),
            properties: RefCell::new(HashMap::from([("prototype".to_owned(), promise_prototype)])),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::PromiseConstructor,
            object_prototype: RefCell::new(None),
        }));

        runtime.builtins.insert(
            "Promise".to_owned(),
            Rc::new(RefCell::new(Binding {
                value: promise_constructor,
                constant: true,
                initialized: true,
            })),
        );

        for (name, encode, component) in [
            ("encodeURI", true, false),
            ("encodeURIComponent", true, true),
            ("decodeURI", false, false),
            ("decodeURIComponent", false, true),
        ] {
            let value = Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: name.to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::Host(Rc::new(move |arguments: &[Value]| {
                    let input = arguments
                        .first()
                        .cloned()
                        .unwrap_or(Value::Undefined)
                        .to_js_string();

                    if input.len() > MAX_URI_INPUT_BYTES {
                        return Err(JsError::LimitExceeded("URI input size"));
                    }

                    let output = if encode {
                        Ok(encode_uri_string(&input, component))
                    } else {
                        decode_uri_string(&input, component)
                    }?;

                    Ok(Value::String(output))
                })),
                object_prototype: RefCell::new(None),
            }));

            runtime.builtins.insert(
                name.to_owned(),
                Rc::new(RefCell::new(Binding {
                    value,
                    constant: true,
                    initialized: true,
                })),
            );
        }

        runtime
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

        if self.globals.contains_key(&name) || self.builtins.contains_key(&name) {
            return Err(JsError::Syntax(format!(
                "Identifier '{name}' has already been declared"
            )));
        }

        if self.globals.len() >= self.binding_limit {
            return Err(JsError::LimitExceeded("bindings per scope"));
        }

        let value = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: name.clone(),
            properties: RefCell::new(HashMap::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::Host(Rc::new(callback)),
            object_prototype: RefCell::new(None),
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
    /// Registers a trusted native constructor that can only be invoked with `new`.
    ///
    /// The callback is responsible for returning the constructed object.
    pub fn register_native_constructor<F>(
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
                "Invalid native constructor name: {name}"
            )));
        }

        if self.globals.contains_key(&name) || self.builtins.contains_key(&name) {
            return Err(JsError::Syntax(format!(
                "Identifier '{name}' has already been declared"
            )));
        }

        if self.globals.len() >= self.binding_limit {
            return Err(JsError::LimitExceeded("bindings per scope"));
        }

        let prototype_object = Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::new(),
            accessors: HashMap::new(),
            prototype: Some(self.object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::new(),
        }));
        let prototype = Value::Object(prototype_object.clone());

        let mut properties = HashMap::new();
        properties.insert("prototype".to_owned(), prototype);

        let mut non_enumerable = HashSet::new();
        non_enumerable.insert("prototype".to_owned());

        let value = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: name.clone(),
            properties: RefCell::new(properties),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(non_enumerable),
            kind: NativeFunctionKind::HostConstructor(Rc::new(callback)),
            object_prototype: RefCell::new(None),
        }));

        prototype_object
            .borrow_mut()
            .properties
            .insert("constructor".to_owned(), value.clone());
        prototype_object
            .borrow_mut()
            .non_enumerable
            .insert("constructor".to_owned());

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

        if self.globals.contains_key(&name) || self.builtins.contains_key(&name) {
            return Err(JsError::Syntax(format!(
                "Identifier '{name}' has already been declared"
            )));
        }

        if self.globals.len() >= self.binding_limit {
            return Err(JsError::LimitExceeded("bindings per scope"));
        }

        let value = Value::NativeFunction(Rc::new(NativeFunctionValue {
            name: name.clone(),
            properties: RefCell::new(HashMap::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            kind: NativeFunctionKind::HostWithContext(Rc::new(callback)),
            object_prototype: RefCell::new(None),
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

        if self.globals.contains_key(&name) || self.builtins.contains_key(&name) {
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

    /// Attaches the host object used for browser-style global properties.
    ///
    /// Call this before evaluating page scripts. Existing engine globals are
    /// exposed on the object unless it already defines the corresponding name.
    pub fn register_global_object(&mut self, object: Rc<dyn HostObject>) -> Result<(), JsError> {
        if self.global_object.is_some() {
            return Err(JsError::Type(
                "A global object is already registered".into(),
            ));
        }

        let mut existing = Vec::new();
        for (name, binding) in self.globals.iter().chain(self.builtins.iter()) {
            existing.push((name.clone(), binding.borrow().value.clone()));
        }

        for (name, value) in existing {
            if !object.has_property(&name)? {
                object.set(&name, value)?;
            }
            self.global_object_bindings.insert(name);
        }

        self.global_object = Some(object);
        Ok(())
    }

    pub fn get_global(&self, name: &str) -> Option<Value> {
        if self.global_object_bindings.contains(name) {
            return self
                .global_object
                .as_ref()
                .and_then(|object| object.get(name).ok());
        }

        if let Some(binding) = self.globals.get(name).or_else(|| self.builtins.get(name)) {
            return Some(binding.borrow().value.clone());
        }

        let object = self.global_object.as_ref()?;
        if object.has_property(name).ok()? {
            object.get(name).ok()
        } else {
            None
        }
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

    fn declare_uninitialized(&mut self, name: &str, constant: bool) -> Result<(), JsError> {
        let binding_limit = self.binding_limit;
        let cell = Rc::new(RefCell::new(Binding {
            value: Value::Undefined,
            constant,
            initialized: false,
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
        if name == "e" && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
            let kind = value
                .as_ref()
                .map(|value| match value {
                    Value::Undefined => "undefined",
                    Value::Null => "null",
                    Value::Boolean(_) => "boolean",
                    Value::Number(_) => "number",
                    Value::String(_) => "string",
                    Value::Function(_) => "function",
                    Value::Object(_) => "object",
                    Value::Array(_) => "array",
                    Value::NativeFunction(_) => "native-function",
                    Value::HostObject(_) => "host-object",
                    Value::ModuleNamespace(_) => "module-namespace",
                })
                .unwrap_or("no-initializer");

            eprintln!(
                "Katz JS e binding write: source=declare_var, call_depth={}, scopes={}, value_kind={kind}",
                self.call_depth,
                self.scopes.len()
            );
        }
        // Function-local var declarations always target the activation scope,
        // even when their initializer executes inside a nested block or try.
        let function_scope_index = self.function_var_scope_indices.last().copied();

        let existing = if let Some(index) = function_scope_index {
            self.scopes
                .get(index)
                .and_then(|scope| scope.get(name))
                .cloned()
        } else if let Some(scope) = self.scopes.last() {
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

        let initial_value = value.unwrap_or(Value::Undefined);

        if let Some(index) = function_scope_index {
            let binding_limit = self.binding_limit;
            let scope = self.scopes.get_mut(index).ok_or_else(|| {
                JsError::Reference("Active function variable scope is unavailable".into())
            })?;

            if scope.len() >= binding_limit {
                return Err(JsError::LimitExceeded("bindings per scope"));
            }

            scope.insert(
                name.to_owned(),
                BindingView {
                    cell: Rc::new(RefCell::new(Binding {
                        value: initial_value,
                        constant: false,
                        initialized: true,
                    })),
                    read_only: false,
                },
            );

            Ok(())
        } else {
            self.declare(name, initial_value, false)
        }
    }

    fn find_binding(&self, name: &str) -> Option<BindingView> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
            .or_else(|| {
                self.globals
                    .get(name)
                    .or_else(|| self.builtins.get(name))
                    .map(|cell| BindingView {
                        cell: cell.clone(),
                        read_only: false,
                    })
            })
    }

    fn read_identifier(&mut self, name: &str, budget: &mut usize) -> Result<Value, JsError> {
        if let Some(view) = self
            .scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).cloned())
        {
            return Self::read_binding(&view);
        }

        if name == "this" {
            if let Some(value) = &self.script_this {
                return Ok(value.clone());
            }
        }

        if self.global_object_bindings.contains(name) {
            if let Some(object) = self.global_object.clone() {
                let receiver = Value::HostObject(object);
                return self.get_property_with_receiver(&receiver, name, &receiver, budget);
            }
        }

        if let Some(cell) = self.globals.get(name).or_else(|| self.builtins.get(name)) {
            return Self::read_binding(&BindingView {
                cell: cell.clone(),
                read_only: false,
            });
        }

        if let Some(object) = self.global_object.clone() {
            if object.has_property(name)? {
                let receiver = Value::HostObject(object);
                return self.get_property_with_receiver(&receiver, name, &receiver, budget);
            }
        }

        if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
            eprintln!(
                "Katz JS unresolved identifier: name={name:?}, call_depth={}",
                self.call_depth
            );
        }

        Err(JsError::Reference(format!("{name} is not defined")))
    }

    fn has_identifier(&self, name: &str) -> Result<bool, JsError> {
        if self.find_binding(name).is_some() {
            return Ok(true);
        }

        if name == "this" && self.script_this.is_some() {
            return Ok(true);
        }

        if let Some(object) = &self.global_object {
            return object.has_property(name);
        }

        Ok(false)
    }

    fn publish_global_binding(
        &mut self,
        name: &str,
        overwrite_existing_property: bool,
    ) -> Result<(), JsError> {
        if !self.scopes.is_empty() {
            return Ok(());
        }

        let Some(object) = self.global_object.clone() else {
            return Ok(());
        };

        let property_exists = object.has_property(name)?;
        if overwrite_existing_property || !property_exists {
            let cell = self
                .globals
                .get(name)
                .or_else(|| self.builtins.get(name))
                .cloned()
                .ok_or_else(|| {
                    JsError::Reference(format!("Global binding '{name}' is not defined"))
                })?;

            let value = Self::read_binding(&BindingView {
                cell,
                read_only: false,
            })?;
            object.set(name, value)?;
        }

        self.global_object_bindings.insert(name.to_owned());
        Ok(())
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
                call_native_function(function, arguments, Value::Undefined, self, &mut budget)
            }
            other => {
                report_non_callable("Runtime::call_value", &other);
                Err(JsError::Type("Value is not callable".into()))
            }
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
            Completion::Break(label) => Err(invalid_break_completion(label)),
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

                    cell.value = Value::Function(Rc::new(FunctionValue::new(
                        name.clone(),
                        parameters.clone(),
                        body.clone(),
                        vec![scope.clone()],
                        self.object_prototype.clone(),
                    )));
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

                    cell.value = Value::Function(Rc::new(FunctionValue::new(
                        name.clone().unwrap_or_default(),
                        parameters.clone(),
                        body.clone(),
                        vec![scope.clone()],
                        self.object_prototype.clone(),
                    )));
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
                                Completion::Break(label) => {
                                    return Err(invalid_break_completion(label));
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

        // Classic scripts receive the registered browser global as `this`.
        // Preserve any enclosing evaluation context, including on errors.
        let script_this = self
            .global_object
            .as_ref()
            .map(|object| Value::HostObject(object.clone()))
            .unwrap_or(Value::Undefined);
        let previous_script_this = self.script_this.replace(script_this);
        let execution = self.execute_statements(&statements, budget);
        self.script_this = previous_script_this;

        match execution? {
            Completion::Normal(value) => Ok(value),
            Completion::Return(_) => Err(JsError::Syntax("return outside function".into())),
            Completion::Break(label) => Err(invalid_break_completion(label)),
        }
    }

    fn tick(budget: &mut usize) -> Result<(), JsError> {
        if *budget == 0 {
            return Err(JsError::LimitExceeded("instruction count"));
        }

        *budget -= 1;
        Ok(())
    }

    fn hoist_function_declarations(
        &mut self,
        statements: &[Stmt],
        budget: &mut usize,
    ) -> Result<(), JsError> {
        let lexical_declarations = statements
            .iter()
            .filter_map(|statement| match statement {
                Stmt::Declaration(name, _, constant) => Some((name.clone(), *constant)),
                _ => None,
            })
            .collect::<Vec<_>>();

        let declarations = statements
            .iter()
            .filter_map(|statement| match statement {
                Stmt::FunctionDeclaration(name, parameters, body) => {
                    Some((name.clone(), parameters.clone(), body.clone()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        fn collect_function_var_declarations(statement: &Stmt, names: &mut HashSet<String>) {
            match statement {
                Stmt::VarDeclaration(declarations) => {
                    names.extend(declarations.iter().map(|(name, _)| name.clone()));
                }
                Stmt::Block(statements) => {
                    for statement in statements {
                        collect_function_var_declarations(statement, names);
                    }
                }
                Stmt::Label(_, body) | Stmt::While(_, body) | Stmt::DoWhile(body, _) => {
                    collect_function_var_declarations(body, names);
                }
                Stmt::If(_, then_branch, else_branch) => {
                    collect_function_var_declarations(then_branch, names);
                    if let Some(else_branch) = else_branch {
                        collect_function_var_declarations(else_branch, names);
                    }
                }
                Stmt::For(initializer, _, _, body) => {
                    if let Some(initializer) = initializer {
                        collect_function_var_declarations(initializer, names);
                    }
                    collect_function_var_declarations(body, names);
                }
                Stmt::ForIn(binding, _, body) => {
                    if let ForInBinding::Var(name) = binding {
                        names.insert(name.clone());
                    }
                    collect_function_var_declarations(body, names);
                }
                Stmt::Switch(_, cases) => {
                    for (_, statements) in cases {
                        for statement in statements {
                            collect_function_var_declarations(statement, names);
                        }
                    }
                }
                Stmt::Try(body, catch_clause, finally_body) => {
                    collect_function_var_declarations(body, names);
                    if let Some((_, catch_body)) = catch_clause {
                        collect_function_var_declarations(catch_body, names);
                    }
                    if let Some(finally_body) = finally_body {
                        collect_function_var_declarations(finally_body, names);
                    }
                }
                // A nested function owns its own function-scoped var bindings.
                Stmt::FunctionDeclaration(_, _, _) => {}
                _ => {}
            }
        }

        let mut var_declarations = HashSet::new();
        for statement in statements {
            collect_function_var_declarations(statement, &mut var_declarations);
        }

        if lexical_declarations.is_empty() && declarations.is_empty() && var_declarations.is_empty()
        {
            return Ok(());
        }

        // Function-scoped var bindings must exist before closures capture
        // the activation scope. Their later initializers still run normally.
        for name in var_declarations {
            Self::tick(budget)?;

            if name == "e" && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                let body_debug = format!("{statements:?}");
                let body_preview: String = body_debug.chars().take(12000).collect();

                eprintln!(
                    "Katz JS e owner function body: call_depth={}, scope_index={}, body={body_preview}",
                    self.call_depth,
                    self.scopes.len().saturating_sub(1)
                );

                eprintln!(
                    "Katz JS e binding write: source=var-hoist, call_depth={}, scope_index={}",
                    self.call_depth,
                    self.scopes.len().saturating_sub(1)
                );
            }

            if lexical_declarations
                .iter()
                .any(|(lexical_name, _)| lexical_name == &name)
            {
                return Err(JsError::Syntax(format!(
                    "Var declaration '{name}' conflicts with a lexical declaration"
                )));
            }

            let existing = self
                .scopes
                .last()
                .and_then(|scope| scope.get(&name))
                .cloned();

            if let Some(view) = existing {
                if view.read_only || view.cell.borrow().constant {
                    return Err(JsError::Syntax(format!(
                        "Var declaration '{name}' conflicts with an existing binding"
                    )));
                }
            } else {
                self.declare(&name, Value::Undefined, false)?;
            }
        }

        // Lexical bindings must exist before closures are created, but remain
        // uninitialized until their declaration statement executes.
        for (name, constant) in lexical_declarations {
            Self::tick(budget)?;

            if declarations
                .iter()
                .any(|(function_name, _, _)| function_name == &name)
            {
                return Err(JsError::Syntax(format!(
                    "Lexical declaration '{name}' conflicts with a function declaration"
                )));
            }

            self.declare_uninitialized(&name, constant)?;
        }

        // Install every binding before creating any closure. The closures
        // then capture maps containing all sibling declarations and share
        // their binding cells.
        for (name, _, _) in &declarations {
            Self::tick(budget)?;

            let existing = self
                .scopes
                .last()
                .and_then(|scope| scope.get(name))
                .cloned();

            if let Some(view) = existing {
                if view.read_only {
                    return Err(JsError::Type(format!(
                        "Cannot initialize function declaration '{name}'"
                    )));
                }
            } else {
                self.declare(name, Value::Undefined, false)?;
            }
        }

        for (name, parameters, body) in declarations {
            Self::tick(budget)?;

            let closure = self.scopes.clone();
            let mut function = FunctionValue::new(
                name.clone(),
                parameters,
                body,
                closure,
                self.object_prototype.clone(),
            );
            function.hoisted_declaration = true;

            let view = self
                .scopes
                .last()
                .and_then(|scope| scope.get(&name))
                .cloned()
                .ok_or_else(|| {
                    JsError::Reference(format!("Hoisted function binding '{name}' was not created"))
                })?;

            if view.read_only {
                return Err(JsError::Type(format!(
                    "Cannot initialize function declaration '{name}'"
                )));
            }

            let mut binding = view.cell.borrow_mut();
            if binding.constant {
                return Err(JsError::Type(format!(
                    "Cannot initialize constant function binding '{name}'"
                )));
            }

            binding.value = Value::Function(Rc::new(function));
            binding.initialized = true;
        }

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
                completion @ (Completion::Return(_) | Completion::Break(_)) => {
                    return Ok(completion);
                }
            }
        }

        Ok(Completion::Normal(last))
    }

    fn execute(&mut self, statement: &Stmt, budget: &mut usize) -> Result<Completion, JsError> {
        Self::tick(budget)?;

        match statement {
            Stmt::Empty => Ok(Completion::Normal(Value::Undefined)),
            Stmt::Break(label) => Ok(Completion::Break(label.clone())),

            Stmt::Label(label, body) => match self.execute(body, budget)? {
                Completion::Break(Some(target)) if target.as_str() == label.as_str() => {
                    Ok(Completion::Normal(Value::Undefined))
                }
                completion => Ok(completion),
            },

            Stmt::Expression(expression) => Ok(Completion::Normal(self.eval(expression, budget)?)),

            Stmt::Declaration(name, expression, constant) => {
                let value = self.eval(expression, budget)?;

                if name == "e" && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                    eprintln!(
                        "Katz JS e binding write: source=lexical-declaration, call_depth={}, value_kind={}",
                        self.call_depth,
                        match &value {
                            Value::Undefined => "undefined",
                            Value::Null => "null",
                            Value::Boolean(_) => "boolean",
                            Value::Number(_) => "number",
                            Value::String(_) => "string",
                            Value::Function(_) => "function",
                            Value::Object(_) => "object",
                            Value::Array(_) => "array",
                            Value::NativeFunction(_) => "native-function",
                            Value::HostObject(_) => "host-object",
                            Value::ModuleNamespace(_) => "module-namespace",
                        }
                    );
                }

                self.initialize_or_declare(name, value.clone(), *constant)?;

                // Top-level let/const declarations are lexical bindings, not
                // properties of the browser global object.
                if self.scopes.is_empty() {
                    self.global_object_bindings.remove(name);
                }

                Ok(Completion::Normal(value))
            }

            Stmt::VarDeclaration(declarations) => {
                for (name, initializer) in declarations {
                    let has_initializer = initializer.is_some();
                    let mut value = match initializer {
                        Some(expression) => Some(self.eval(expression, budget)?),
                        None => None,
                    };

                    if name == "e" && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                        let kind = value
                            .as_ref()
                            .map(|value| match value {
                                Value::Undefined => "undefined",
                                Value::Null => "null",
                                Value::Boolean(_) => "boolean",
                                Value::Number(_) => "number",
                                Value::String(_) => "string",
                                Value::Function(_) => "function",
                                Value::Object(_) => "object",
                                Value::Array(_) => "array",
                                Value::NativeFunction(_) => "native-function",
                                Value::HostObject(_) => "host-object",
                                Value::ModuleNamespace(_) => "module-namespace",
                            })
                            .unwrap_or("no-initializer");

                        eprintln!(
                            "Katz JS e binding write: source=var-statement, call_depth={}, value_kind={kind}",
                            self.call_depth
                        );
                    }

                    // `var name;` must preserve a property that was already
                    // created through `window.name`.
                    if value.is_none() && self.scopes.is_empty() {
                        if let Some(object) = &self.global_object {
                            if object.has_property(name)? {
                                value = Some(object.get(name)?);
                            }
                        }
                    }

                    self.declare_var(name, value)?;

                    if self.scopes.is_empty() {
                        self.publish_global_binding(name, has_initializer)?;
                    }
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

            Stmt::DoWhile(body, condition) => {
                let mut last = Value::Undefined;
                let mut iterations = 0usize;

                loop {
                    match self.execute(body, budget)? {
                        Completion::Normal(value) => last = value,
                        Completion::Break(None) => break,
                        completion @ (Completion::Return(_) | Completion::Break(Some(_))) => {
                            return Ok(completion);
                        }
                    }

                    iterations += 1;
                    if iterations > self.instruction_limit {
                        return Err(JsError::LimitExceeded("loop iterations"));
                    }

                    if !self.eval(condition, budget)?.is_truthy() {
                        break;
                    }
                }

                Ok(Completion::Normal(last))
            }

            Stmt::While(condition, body) => {
                let mut last = Value::Undefined;
                let mut iterations = 0usize;

                while self.eval(condition, budget)?.is_truthy() {
                    match self.execute(body, budget)? {
                        Completion::Normal(value) => last = value,
                        Completion::Break(None) => break,
                        completion @ (Completion::Return(_) | Completion::Break(Some(_))) => {
                            return Ok(completion);
                        }
                    }

                    iterations += 1;

                    if iterations > self.instruction_limit {
                        return Err(JsError::LimitExceeded("loop iterations"));
                    }
                }

                Ok(Completion::Normal(last))
            }

            Stmt::For(initializer, condition, update, body) => {
                let lexical_scope =
                    matches!(initializer.as_deref(), Some(Stmt::Declaration(_, _, _)));

                if lexical_scope {
                    if self.scopes.len() >= self.scope_depth_limit {
                        return Err(JsError::LimitExceeded("scope depth"));
                    }
                    self.scopes.push(HashMap::new());
                }

                let result = (|| {
                    if let Some(initializer) = initializer {
                        match self.execute(initializer, budget)? {
                            Completion::Normal(_) => {}
                            completion @ (Completion::Return(_) | Completion::Break(_)) => {
                                return Ok(completion);
                            }
                        }
                    }

                    let mut last = Value::Undefined;
                    let mut iterations = 0usize;

                    loop {
                        if let Some(condition) = condition {
                            if !self.eval(condition, budget)?.is_truthy() {
                                break;
                            }
                        }

                        match self.execute(body, budget)? {
                            Completion::Normal(value) => last = value,
                            Completion::Break(None) => break,
                            completion @ (Completion::Return(_) | Completion::Break(Some(_))) => {
                                return Ok(completion);
                            }
                        }

                        if let Some(update) = update {
                            self.eval(update, budget)?;
                        }

                        iterations += 1;
                        if iterations > self.instruction_limit {
                            return Err(JsError::LimitExceeded("loop iterations"));
                        }
                    }

                    Ok(Completion::Normal(last))
                })();

                if lexical_scope {
                    self.scopes.pop();
                }

                result
            }

            Stmt::ForIn(binding_kind, iterable, body) => {
                let iterable = self.eval(iterable, budget)?;
                let keys = enumerable_property_keys(&iterable, self.object_property_limit)?;
                let lexical_scope = matches!(binding_kind, ForInBinding::Lexical(_, _));

                if lexical_scope {
                    if self.scopes.len() >= self.scope_depth_limit {
                        return Err(JsError::LimitExceeded("scope depth"));
                    }
                    self.scopes.push(HashMap::new());
                }

                let result = (|| {
                    let mut last = Value::Undefined;

                    for key in keys {
                        Self::tick(budget)?;
                        let value = Value::String(key);

                        match binding_kind {
                            ForInBinding::Existing(name) => {
                                let target = self.resolve_assignment_target(
                                    &Expr::Variable(name.clone()),
                                    budget,
                                )?;

                                match target {
                                    AssignmentTarget::Binding(view) => {
                                        if view.read_only {
                                            return Err(JsError::Type(
                                                "Cannot assign to an imported binding".into(),
                                            ));
                                        }

                                        let mut cell = view.cell.borrow_mut();
                                        if !cell.initialized {
                                            return Err(JsError::Reference(
                                                "Cannot access an uninitialized binding".into(),
                                            ));
                                        }
                                        if cell.constant {
                                            return Err(JsError::Type(
                                                "Assignment to constant variable".into(),
                                            ));
                                        }
                                        cell.value = value;
                                    }
                                    AssignmentTarget::GlobalObjectProperty(object, property) => {
                                        object.set(&property, value)?;
                                    }
                                    AssignmentTarget::Property(_, _) => {
                                        return Err(JsError::Syntax(
                                            "Invalid for-in assignment target".into(),
                                        ));
                                    }
                                }
                            }

                            ForInBinding::Var(name) => {
                                self.declare_var(name, Some(value))?;
                                if self.scopes.is_empty() {
                                    self.publish_global_binding(name, true)?;
                                }
                            }

                            ForInBinding::Lexical(name, constant) => {
                                let scope =
                                    self.scopes.last_mut().expect("for-in lexical scope exists");

                                scope.insert(
                                    name.clone(),
                                    BindingView {
                                        cell: Rc::new(RefCell::new(Binding {
                                            value,
                                            constant: *constant,
                                            initialized: true,
                                        })),
                                        read_only: false,
                                    },
                                );
                            }
                        }

                        match self.execute(body, budget)? {
                            Completion::Normal(value) => last = value,
                            Completion::Break(None) => break,
                            completion @ (Completion::Return(_) | Completion::Break(Some(_))) => {
                                return Ok(completion);
                            }
                        }
                    }

                    Ok(Completion::Normal(last))
                })();

                if lexical_scope {
                    self.scopes.pop();
                }

                result
            }

            Stmt::Switch(discriminant, cases) => {
                let discriminant = self.eval(discriminant, budget)?;

                if self.scopes.len() >= self.scope_depth_limit {
                    return Err(JsError::LimitExceeded("scope depth"));
                }
                self.scopes.push(HashMap::new());

                let result = (|| {
                    let mut default_index = None;
                    let mut selected_index = None;

                    for (index, (test, _)) in cases.iter().enumerate() {
                        match test {
                            Some(test) => {
                                if self.eval(test, budget)? == discriminant {
                                    selected_index = Some(index);
                                    break;
                                }
                            }
                            None => default_index = Some(index),
                        }
                    }

                    let Some(start) = selected_index.or(default_index) else {
                        return Ok(Completion::Normal(Value::Undefined));
                    };

                    let mut last = Value::Undefined;

                    for (_, statements) in cases.iter().skip(start) {
                        match self.execute_statements(statements, budget)? {
                            Completion::Normal(value) => last = value,
                            Completion::Break(None) => {
                                return Ok(Completion::Normal(last));
                            }
                            completion @ (Completion::Return(_) | Completion::Break(Some(_))) => {
                                return Ok(completion);
                            }
                        }
                    }

                    Ok(Completion::Normal(last))
                })();

                self.scopes.pop();
                result
            }

            Stmt::FunctionDeclaration(name, parameters, body) => {
                if let Some(view) = self
                    .scopes
                    .last()
                    .and_then(|scope| scope.get(name))
                    .cloned()
                {
                    let existing = Self::read_binding(&view)?;
                    if matches!(
                        &existing,
                        Value::Function(function)
                            if function.hoisted_declaration && function.name == *name
                    ) {
                        return Ok(Completion::Normal(existing));
                    }
                }

                let function = Rc::new(FunctionValue::new(
                    name.clone(),
                    parameters.clone(),
                    body.clone(),
                    self.scopes.clone(),
                    self.object_prototype.clone(),
                ));

                let value = Value::Function(function);
                self.declare(name, value.clone(), false)?;

                if self.scopes.is_empty() {
                    self.publish_global_binding(name, true)?;
                }

                Ok(Completion::Normal(value))
            }

            Stmt::Try(body, catch_clause, finally_body) => {
                let pending = match self.execute(body, budget) {
                    Ok(completion) => Ok(completion),

                    Err(JsError::Thrown(value)) => {
                        if let Some((binding, catch_body)) = catch_clause {
                            if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                                eprintln!("Katz JS caught thrown value: {value:?}");
                            }
                            self.execute_catch_clause(binding.as_deref(), catch_body, value, budget)
                        } else {
                            Err(JsError::Thrown(value))
                        }
                    }

                    Err(error @ JsError::LimitExceeded(_)) => Err(error),

                    Err(error) => {
                        if let Some((binding, catch_body)) = catch_clause {
                            if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                                eprintln!("Katz JS caught runtime exception: {error:?}");
                            }
                            self.execute_catch_clause(
                                binding.as_deref(),
                                catch_body,
                                js_error_to_value(error),
                                budget,
                            )
                        } else {
                            Err(error)
                        }
                    }
                };

                if let Some(finally_body) = finally_body {
                    match self.execute(finally_body, budget) {
                        Ok(Completion::Normal(_)) => pending,
                        overriding_completion => overriding_completion,
                    }
                } else {
                    pending
                }
            }

            Stmt::Throw(expression) => {
                let value = self.eval(expression, budget)?;

                if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                    let message = value.get_own_property("message");
                    if message
                        .as_ref()
                        .is_some_and(|message| message.to_js_string().contains("sharedUi"))
                    {
                        eprintln!(
                            "Katz JS sharedUi throw: expression={expression:?}, name={:?}, message={message:?}, value={value:?}",
                            value.get_own_property("name"),
                        );
                    }
                }

                Err(JsError::Thrown(value))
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

    fn execute_catch_clause(
        &mut self,
        binding: Option<&str>,
        body: &Stmt,
        value: Value,
        budget: &mut usize,
    ) -> Result<Completion, JsError> {
        if self.scopes.len() >= self.scope_depth_limit {
            return Err(JsError::LimitExceeded("scope depth"));
        }

        self.scopes.push(HashMap::new());
        let result = (|| {
            if let Some(binding) = binding {
                self.declare(binding, value, false)?;
            }
            self.execute(body, budget)
        })();
        self.scopes.pop();
        result
    }

    fn array_prototype(&self) -> Result<Value, JsError> {
        let binding = self
            .builtins
            .get("Array")
            .ok_or_else(|| JsError::Type("Array constructor is unavailable".into()))?;
        let constructor = binding.borrow().value.clone();

        let Value::NativeFunction(function) = constructor else {
            return Err(JsError::Type("Array constructor is invalid".into()));
        };

        match &function.kind {
            NativeFunctionKind::ArrayConstructor(prototype) => Ok(prototype.borrow().clone()),
            _ => Err(JsError::Type("Array prototype is unavailable".into())),
        }
    }

    fn json_value_to_js(
        &self,
        value: serde_json::Value,
        array_prototype: &Value,
        depth: usize,
        node_count: &mut usize,
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        Self::tick(budget)?;

        if depth > MAX_PROTOTYPE_CHAIN_DEPTH {
            return Err(JsError::LimitExceeded("JSON nesting depth"));
        }

        *node_count = node_count.saturating_add(1);
        if *node_count > 100_000 {
            return Err(JsError::LimitExceeded("JSON value count"));
        }

        match value {
            serde_json::Value::Null => Ok(Value::Null),
            serde_json::Value::Bool(value) => Ok(Value::Boolean(value)),
            serde_json::Value::Number(value) => value
                .as_f64()
                .map(Value::Number)
                .ok_or_else(|| JsError::Syntax("JSON number is out of range".into())),
            serde_json::Value::String(value) => Ok(Value::String(value)),
            serde_json::Value::Array(values) => {
                if values.len() > MAX_ARRAY_LENGTH {
                    return Err(JsError::LimitExceeded("array length"));
                }

                let mut elements = Vec::with_capacity(values.len());
                for value in values {
                    elements.push(self.json_value_to_js(
                        value,
                        array_prototype,
                        depth + 1,
                        node_count,
                        budget,
                    )?);
                }

                let array = Value::array(elements)?;
                if let Value::Array(array_value) = &array {
                    *array_value.prototype.borrow_mut() = Some(array_prototype.clone());
                }
                Ok(array)
            }
            serde_json::Value::Object(values) => {
                if values.len() > self.object_property_limit {
                    return Err(JsError::LimitExceeded("object property count"));
                }

                let mut properties = HashMap::with_capacity(values.len());
                for (key, value) in values {
                    properties.insert(
                        key,
                        self.json_value_to_js(
                            value,
                            array_prototype,
                            depth + 1,
                            node_count,
                            budget,
                        )?,
                    );
                }

                Ok(Value::Object(Rc::new(RefCell::new(ObjectValue {
                    properties,
                    accessors: HashMap::new(),
                    prototype: Some(self.object_prototype.clone()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: HashSet::new(),
                }))))
            }
        }
    }

    fn json_parse(&mut self, arguments: &[Value], budget: &mut usize) -> Result<Value, JsError> {
        let source = arguments
            .first()
            .map(Value::to_js_string)
            .unwrap_or_else(|| "undefined".to_owned());

        if source.len() > MAX_SOURCE_SIZE {
            return Err(JsError::LimitExceeded("JSON source size"));
        }

        if arguments
            .get(1)
            .is_some_and(|value| matches!(value, Value::Function(_) | Value::NativeFunction(_)))
        {
            return Err(JsError::Unsupported(
                "JSON.parse reviver functions are not supported yet".into(),
            ));
        }

        let parsed: serde_json::Value = serde_json::from_str(&source).map_err(|error| {
            let bytes = source.as_bytes();
            let first = bytes.first().copied().unwrap_or_default();
            let second = bytes.get(1).copied().unwrap_or_default();
            eprintln!(
                "Katz JS JSON.parse rejected input: bytes={}, prefix_hex={first:02x}{second:02x}",
                bytes.len()
            );
            JsError::Syntax(format!("Invalid JSON: {error}"))
        })?;

        let array_prototype = self.array_prototype()?;
        let mut node_count = 0;
        self.json_value_to_js(parsed, &array_prototype, 0, &mut node_count, budget)
    }

    fn json_stringify(
        &mut self,
        arguments: &[Value],
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        let input = arguments.first().cloned().unwrap_or(Value::Undefined);

        let replacer = match arguments.get(1) {
            Some(value @ (Value::Function(_) | Value::NativeFunction(_))) => Some(value.clone()),
            _ => None,
        };

        let property_list = match arguments.get(1) {
            Some(Value::Array(array)) => {
                let elements = array
                    .elements
                    .try_borrow()
                    .map_err(|_| JsError::Type("Replacer array is already borrowed".into()))?
                    .clone();
                let holes = array
                    .holes
                    .try_borrow()
                    .map_err(|_| JsError::Type("Replacer array is already borrowed".into()))?
                    .clone();

                let mut keys = Vec::new();
                let mut seen = HashSet::new();

                for (index, value) in elements.into_iter().enumerate() {
                    if holes.contains(&index) {
                        continue;
                    }

                    let key = match value {
                        Value::String(value) => Some(value),
                        Value::Number(_) => Some(value.to_js_string()),
                        _ => None,
                    };

                    if let Some(key) = key {
                        if seen.insert(key.clone()) {
                            keys.push(key);
                        }
                    }
                }

                Some(keys)
            }
            _ => None,
        };

        let gap = match arguments.get(2) {
            Some(Value::Number(value)) if value.is_finite() => {
                " ".repeat((*value).trunc().clamp(0.0, 10.0) as usize)
            }
            Some(Value::String(value)) => value.chars().take(10).collect(),
            _ => String::new(),
        };

        let holder = Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([("".to_owned(), input.clone())]),
            accessors: HashMap::new(),
            prototype: Some(self.object_prototype.clone()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::new(),
        })));

        let mut stack = Vec::new();
        match self.json_stringify_value(
            input,
            "",
            &holder,
            replacer.as_ref(),
            property_list.as_deref(),
            &gap,
            0,
            &mut stack,
            budget,
        )? {
            Some(output) => Ok(Value::String(output)),
            None => Ok(Value::Undefined),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn json_stringify_value(
        &mut self,
        mut value: Value,
        key: &str,
        holder: &Value,
        replacer: Option<&Value>,
        property_list: Option<&[String]>,
        gap: &str,
        depth: usize,
        stack: &mut Vec<Value>,
        budget: &mut usize,
    ) -> Result<Option<String>, JsError> {
        Self::tick(budget)?;

        if depth > MAX_PROTOTYPE_CHAIN_DEPTH {
            return Err(JsError::LimitExceeded("JSON nesting depth"));
        }

        let can_have_to_json = matches!(
            &value,
            Value::Object(_)
                | Value::Array(_)
                | Value::Function(_)
                | Value::NativeFunction(_)
                | Value::HostObject(_)
                | Value::ModuleNamespace(_)
        );

        if can_have_to_json {
            let to_json = self.get_property_with_receiver(&value, "toJSON", &value, budget)?;
            if matches!(&to_json, Value::Function(_) | Value::NativeFunction(_)) {
                value = self.call_with_this(
                    to_json,
                    value.clone(),
                    vec![Value::String(key.to_owned())],
                    budget,
                )?;
            }
        }

        if let Some(replacer) = replacer {
            value = self.call_with_this(
                replacer.clone(),
                holder.clone(),
                vec![Value::String(key.to_owned()), value],
                budget,
            )?;
        }

        match value {
            Value::Undefined | Value::Function(_) | Value::NativeFunction(_) => Ok(None),
            Value::Null => Ok(Some("null".to_owned())),
            Value::Boolean(value) => Ok(Some(if value { "true" } else { "false" }.to_owned())),
            Value::Number(value) => {
                if !value.is_finite() {
                    return Ok(Some("null".to_owned()));
                }

                let normalized = if value == 0.0 { 0.0 } else { value };
                Ok(Some(normalized.to_string()))
            }
            Value::String(value) => Ok(Some(json_quote_string(&value)?)),
            value @ Value::Array(_) => {
                if stack.contains(&value) {
                    return Err(JsError::Type(
                        "Converting circular structure to JSON".into(),
                    ));
                }

                stack.push(value.clone());
                let result = (|| {
                    let Value::Array(array) = &value else {
                        unreachable!()
                    };
                    let length = array
                        .elements
                        .try_borrow()
                        .map_err(|_| JsError::Type("Array is already borrowed".into()))?
                        .len();

                    let mut output = String::new();
                    json_append_bounded(&mut output, "[")?;

                    for index in 0..length {
                        if index > 0 {
                            json_append_bounded(&mut output, ",")?;
                        }
                        if !gap.is_empty() {
                            json_append_bounded(&mut output, "\n")?;
                            json_append_indent(&mut output, gap, depth + 1)?;
                        }

                        let child_key = index.to_string();
                        let child_value =
                            self.get_property_with_receiver(&value, &child_key, &value, budget)?;
                        let child = self.json_stringify_value(
                            child_value,
                            &child_key,
                            &value,
                            replacer,
                            property_list,
                            gap,
                            depth + 1,
                            stack,
                            budget,
                        )?;

                        json_append_bounded(&mut output, child.as_deref().unwrap_or("null"))?;
                    }

                    if length > 0 && !gap.is_empty() {
                        json_append_bounded(&mut output, "\n")?;
                        json_append_indent(&mut output, gap, depth)?;
                    }
                    json_append_bounded(&mut output, "]")?;
                    Ok(output)
                })();
                stack.pop();
                result.map(Some)
            }
            value @ (Value::Object(_) | Value::HostObject(_) | Value::ModuleNamespace(_)) => {
                if stack.contains(&value) {
                    return Err(JsError::Type(
                        "Converting circular structure to JSON".into(),
                    ));
                }

                stack.push(value.clone());
                let result = (|| {
                    let keys = match property_list {
                        Some(keys) => keys.to_vec(),
                        None => object_own_keys(&value, false)?,
                    };

                    let mut output = String::new();
                    json_append_bounded(&mut output, "{")?;
                    let mut emitted = 0usize;

                    for child_key in keys {
                        let child_value =
                            self.get_property_with_receiver(&value, &child_key, &value, budget)?;
                        let Some(child) = self.json_stringify_value(
                            child_value,
                            &child_key,
                            &value,
                            replacer,
                            property_list,
                            gap,
                            depth + 1,
                            stack,
                            budget,
                        )?
                        else {
                            continue;
                        };

                        if emitted > 0 {
                            json_append_bounded(&mut output, ",")?;
                        }
                        if !gap.is_empty() {
                            json_append_bounded(&mut output, "\n")?;
                            json_append_indent(&mut output, gap, depth + 1)?;
                        }

                        json_append_bounded(&mut output, &json_quote_string(&child_key)?)?;
                        json_append_bounded(&mut output, if gap.is_empty() { ":" } else { ": " })?;
                        json_append_bounded(&mut output, &child)?;
                        emitted += 1;
                    }

                    if emitted > 0 && !gap.is_empty() {
                        json_append_bounded(&mut output, "\n")?;
                        json_append_indent(&mut output, gap, depth)?;
                    }
                    json_append_bounded(&mut output, "}")?;
                    Ok(output)
                })();
                stack.pop();
                result.map(Some)
            }
        }
    }

    fn coerce_property_key(
        &mut self,
        value: &Value,
        budget: &mut usize,
    ) -> Result<String, JsError> {
        if is_primitive_value(value) {
            return Ok(value.to_js_string());
        }

        for method_name in ["toString", "valueOf"] {
            let method = self.get_property_with_receiver(value, method_name, value, budget)?;

            if !matches!(&method, Value::Function(_) | Value::NativeFunction(_)) {
                continue;
            }

            let primitive = self.call_with_this(method, value.clone(), Vec::new(), budget)?;

            if is_primitive_value(&primitive) {
                return Ok(primitive.to_js_string());
            }
        }

        Err(JsError::Type(
            "Cannot convert object to a property key".into(),
        ))
    }

    fn get_property_with_receiver(
        &mut self,
        object: &Value,
        property: &str,
        receiver: &Value,
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        Self::tick(budget)?;

        match object {
            Value::Object(object) => {
                let (data, accessor, prototype) = {
                    let object = object.borrow();
                    (
                        object.properties.get(property).cloned(),
                        object.accessors.get(property).cloned(),
                        object.prototype.clone(),
                    )
                };

                if let Some(accessor) = accessor {
                    return match accessor.getter {
                        Some(getter) => {
                            self.call_with_this(getter, receiver.clone(), Vec::new(), budget)
                        }
                        None => Ok(Value::Undefined),
                    };
                }

                if let Some(value) = data {
                    return Ok(value);
                }

                if let Some(prototype) = prototype {
                    return self.get_property_with_receiver(&prototype, property, receiver, budget);
                }

                Ok(Value::Undefined)
            }

            Value::HostObject(host) => {
                if let Some(accessor) = host.accessor_descriptor(property)? {
                    return match accessor.getter {
                        Some(getter) => {
                            self.call_with_this(getter, receiver.clone(), Vec::new(), budget)
                        }
                        None => Ok(Value::Undefined),
                    };
                }

                if host.has_property(property)? {
                    return host.get(property);
                }

                if let Some(prototype) = host.prototype() {
                    return self.get_property_with_receiver(&prototype, property, receiver, budget);
                }

                host.get(property)
            }

            _ => get_property(object, property),
        }
    }

    fn find_inherited_accessor(
        &self,
        object: &Value,
        property: &str,
        depth: usize,
    ) -> Result<Option<HostAccessorDescriptor>, JsError> {
        if depth > MAX_PROTOTYPE_CHAIN_DEPTH {
            return Err(JsError::LimitExceeded("prototype chain depth"));
        }

        match object {
            Value::Object(object) => {
                let (accessor, has_data, prototype) = {
                    let object = object.borrow();
                    (
                        object.accessors.get(property).cloned(),
                        object.properties.contains_key(property),
                        object.prototype.clone(),
                    )
                };

                if accessor.is_some() {
                    return Ok(accessor);
                }

                if has_data {
                    return Ok(None);
                }

                match prototype {
                    Some(prototype) => {
                        self.find_inherited_accessor(&prototype, property, depth + 1)
                    }
                    None => Ok(None),
                }
            }

            Value::HostObject(host) => {
                if let Some(accessor) = host.accessor_descriptor(property)? {
                    return Ok(Some(accessor));
                }

                if host.has_property(property)? {
                    return Ok(None);
                }

                Ok(None)
            }

            _ => Ok(None),
        }
    }

    fn set_property_with_receiver(
        &mut self,
        object: &Value,
        property: &str,
        value: Value,
        receiver: &Value,
        budget: &mut usize,
    ) -> Result<(), JsError> {
        Self::tick(budget)?;

        let accessor = match object {
            Value::Object(object) => {
                let (own_accessor, has_data, prototype) = {
                    let object = object.borrow();
                    (
                        object.accessors.get(property).cloned(),
                        object.properties.contains_key(property),
                        object.prototype.clone(),
                    )
                };

                if let Some(accessor) = own_accessor {
                    Some(accessor)
                } else if has_data {
                    set_property(
                        &Value::Object(object.clone()),
                        property,
                        value,
                        self.object_property_limit,
                    )?;
                    return Ok(());
                } else if let Some(prototype) = prototype {
                    self.find_inherited_accessor(&prototype, property, 0)?
                } else {
                    None
                }
            }

            Value::HostObject(host) => host.accessor_descriptor(property)?,

            _ => {
                set_property(object, property, value, self.object_property_limit)?;
                return Ok(());
            }
        };

        if let Some(accessor) = accessor {
            let Some(setter) = accessor.setter else {
                if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                    if let Value::HostObject(host) = object {
                        eprintln!(
                            "Katz JS getter-only host assignment: host_type={}, property={}",
                            host.host_type_name(),
                            property
                        );
                    }
                }
                return Err(JsError::Type(format!(
                    "Property '{property}' has no setter"
                )));
            };

            self.call_with_this(setter, receiver.clone(), vec![value], budget)?;
            return Ok(());
        }

        set_property(object, property, value, self.object_property_limit)
    }

    fn object_define_property_from_arguments(
        &mut self,
        arguments: &[Value],
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        let target = arguments
            .first()
            .ok_or_else(|| JsError::Type("Object.defineProperty requires a target".into()))?;

        if is_object_like(target) && object_is_frozen(target)? {
            return Err(JsError::Type(
                "Cannot define properties on a frozen object".into(),
            ));
        }
        let property = match arguments.get(1) {
            Some(value) => self.coerce_property_key(value, budget)?,
            None => String::new(),
        };
        let descriptor = arguments
            .get(2)
            .ok_or_else(|| JsError::Type("Object.defineProperty requires a descriptor".into()))?;

        if !matches!(descriptor, Value::Object(_)) {
            return Err(JsError::Type(
                "Property descriptor must be an object".into(),
            ));
        }

        let has_get = has_property(descriptor, "get")?;
        let has_set = has_property(descriptor, "set")?;
        let has_value = has_property(descriptor, "value")?;
        let has_writable = has_property(descriptor, "writable")?;

        if (has_get || has_set) && (has_value || has_writable) {
            return Err(JsError::Type(
                "A property descriptor cannot be both an accessor and a data descriptor".into(),
            ));
        }

        if has_get || has_set {
            let getter_value = if has_get {
                self.get_property_with_receiver(descriptor, "get", descriptor, budget)?
            } else {
                Value::Undefined
            };
            let setter_value = if has_set {
                self.get_property_with_receiver(descriptor, "set", descriptor, budget)?
            } else {
                Value::Undefined
            };

            let getter = match getter_value {
                Value::Undefined => None,
                value @ (Value::Function(_) | Value::NativeFunction(_)) => Some(value),
                _ => return Err(JsError::Type("Property getter must be callable".into())),
            };

            let setter = match setter_value {
                Value::Undefined => None,
                value @ (Value::Function(_) | Value::NativeFunction(_)) => Some(value),
                _ => return Err(JsError::Type("Property setter must be callable".into())),
            };

            let enumerable = if has_property(descriptor, "enumerable")? {
                self.get_property_with_receiver(descriptor, "enumerable", descriptor, budget)?
                    .is_truthy()
            } else {
                false
            };

            let configurable = if has_property(descriptor, "configurable")? {
                self.get_property_with_receiver(descriptor, "configurable", descriptor, budget)?
                    .is_truthy()
            } else {
                false
            };

            let accessor = HostAccessorDescriptor {
                getter,
                setter,
                enumerable,
                configurable,
            };

            match target {
                Value::Object(object) => {
                    let mut object = object.borrow_mut();
                    let exists = object.properties.contains_key(&property)
                        || object.accessors.contains_key(&property);

                    if !exists
                        && object.properties.len() + object.accessors.len()
                            >= self.object_property_limit
                    {
                        return Err(JsError::LimitExceeded("object properties"));
                    }

                    object.properties.remove(&property);
                    object.accessors.insert(property, accessor);
                }

                Value::HostObject(host) => {
                    if !host.define_accessor(&property, accessor)? {
                        return Err(JsError::Unsupported(
                            "This host object does not support accessor definitions".into(),
                        ));
                    }
                }

                _ => {
                    return Err(JsError::Unsupported(
                        "Accessor descriptors are supported only on ordinary and host objects"
                            .into(),
                    ));
                }
            }

            return Ok(target.clone());
        }

        for attribute in ["writable", "configurable"] {
            if has_property(descriptor, attribute)? {
                let value =
                    self.get_property_with_receiver(descriptor, attribute, descriptor, budget)?;

                if !matches!(value, Value::Undefined | Value::Boolean(true)) {
                    return Err(JsError::Unsupported(
                        "Non-default writable/configurable data descriptor attributes are not implemented".into(),
                    ));
                }
            }
        }

        let enumerable = if has_property(descriptor, "enumerable")? {
            self.get_property_with_receiver(descriptor, "enumerable", descriptor, budget)?
                .is_truthy()
        } else {
            false
        };

        let value = if has_value {
            self.get_property_with_receiver(descriptor, "value", descriptor, budget)?
        } else {
            Value::Undefined
        };

        match target {
            Value::Object(object) => {
                object.borrow_mut().accessors.remove(&property);
                set_property(target, &property, value, self.object_property_limit)?;

                let mut object = object.borrow_mut();
                if enumerable {
                    object.non_enumerable.remove(&property);
                } else {
                    object.non_enumerable.insert(property.clone());
                }
            }
            Value::Array(array) => {
                if property == "length" && enumerable {
                    return Err(JsError::Unsupported(
                        "Array length cannot be made enumerable".into(),
                    ));
                }

                // Numeric array indices have additional hole/shift semantics.
                // Keep those descriptors enumerable until those semantics are
                // implemented; named array expandos support both states.
                if array_index(&property).is_some() && !enumerable {
                    return Err(JsError::Unsupported(
                        "Non-enumerable numeric array index descriptors are not implemented".into(),
                    ));
                }

                set_property(target, &property, value, self.object_property_limit)?;

                if property != "length" {
                    let mut non_enumerable = array.non_enumerable.borrow_mut();
                    if enumerable {
                        non_enumerable.remove(&property);
                    } else {
                        non_enumerable.insert(property.clone());
                    }
                }
            }
            Value::Function(function) => {
                set_property(target, &property, value, self.object_property_limit)?;
                let mut hidden = function.non_enumerable.borrow_mut();
                if enumerable {
                    hidden.remove(&property);
                } else {
                    hidden.insert(property.clone());
                }
            }
            Value::NativeFunction(function) => {
                set_property(target, &property, value, self.object_property_limit)?;
                let mut hidden = function.non_enumerable.borrow_mut();
                if enumerable {
                    hidden.remove(&property);
                } else {
                    hidden.insert(property.clone());
                }
            }
            Value::HostObject(host) => {
                if host.accessor_descriptor(&property)?.is_some() {
                    return Err(JsError::Unsupported(
                        "Redefining a host accessor as a data property is not supported".into(),
                    ));
                }

                let defined = host.define_data_property(&property, value.clone(), enumerable)?;

                if !defined {
                    if !enumerable {
                        if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                            eprintln!(
                                "Katz JS non-enumerable host descriptor: host_type={}, property={property:?}",
                                host.host_type_name()
                            );
                        }
                        return Err(JsError::Unsupported(
                            "Non-enumerable data properties are not supported on host objects"
                                .into(),
                        ));
                    }

                    host.set(&property, value)?;
                }
            }
            _ => {
                if !enumerable {
                    return Err(JsError::Unsupported(
                        "Non-enumerable data properties are not supported on this value".into(),
                    ));
                }
                set_property(target, &property, value, self.object_property_limit)?;
            }
        }

        Ok(target.clone())
    }

    fn object_define_properties_from_arguments(
        &mut self,
        arguments: &[Value],
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        let target = arguments
            .first()
            .ok_or_else(|| JsError::Type("Object.defineProperties requires a target".into()))?;
        let descriptors = arguments.get(1).ok_or_else(|| {
            JsError::Type("Object.defineProperties requires a properties object".into())
        })?;

        if !is_object_like(target) {
            return Err(JsError::Type(
                "Object.defineProperties target must be an object".into(),
            ));
        }

        if !is_object_like(descriptors) {
            return Err(JsError::Type(
                "Object.defineProperties properties must be an object".into(),
            ));
        }

        // Collect and normalize all enumerable own descriptors before
        // changing the target. Descriptor getters are evaluated only once.
        let keys = object_own_keys(descriptors, false)?;
        let mut prepared = Vec::with_capacity(keys.len());

        for property in keys {
            Self::tick(budget)?;

            let descriptor =
                self.get_property_with_receiver(descriptors, &property, descriptors, budget)?;

            if !matches!(&descriptor, Value::Object(_)) {
                return Err(JsError::Type(
                    "Property descriptor must be an object".into(),
                ));
            }

            let mut fields = HashMap::new();

            for field in [
                "get",
                "set",
                "value",
                "writable",
                "enumerable",
                "configurable",
            ] {
                if has_property(&descriptor, field)? {
                    let value =
                        self.get_property_with_receiver(&descriptor, field, &descriptor, budget)?;
                    fields.insert(field.to_owned(), value);
                }
            }

            let normalized_descriptor = Value::Object(Rc::new(RefCell::new(ObjectValue {
                properties: fields,
                accessors: HashMap::new(),
                prototype: Some(self.object_prototype.clone()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: HashSet::new(),
            })));

            // Validate each normalized descriptor against a temporary
            // object. This catches invalid descriptors before target writes.
            let validation_target = Value::Object(Rc::new(RefCell::new(ObjectValue {
                properties: HashMap::new(),
                accessors: HashMap::new(),
                prototype: Some(self.object_prototype.clone()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: HashSet::new(),
            })));

            self.object_define_property_from_arguments(
                &[
                    validation_target,
                    Value::String(property.clone()),
                    normalized_descriptor.clone(),
                ],
                budget,
            )?;

            prepared.push((property, normalized_descriptor));
        }

        // Check the ordinary-object property quota before applying the set.
        if let Value::Object(object) = target {
            let object = object.borrow();
            let additional = prepared
                .iter()
                .filter(|(property, _)| {
                    !object.properties.contains_key(property)
                        && !object.accessors.contains_key(property)
                })
                .count();

            if object
                .properties
                .len()
                .saturating_add(object.accessors.len())
                .saturating_add(additional)
                > self.object_property_limit
            {
                return Err(JsError::LimitExceeded("object properties"));
            }
        }

        for (property, descriptor) in prepared {
            self.object_define_property_from_arguments(
                &[target.clone(), Value::String(property), descriptor],
                budget,
            )?;
        }

        Ok(target.clone())
    }

    fn object_get_own_property_descriptor_from_arguments(
        &mut self,
        arguments: &[Value],
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        let target = arguments.first().ok_or_else(|| {
            JsError::Type("Object.getOwnPropertyDescriptor requires a target".into())
        })?;
        let property = arguments
            .get(1)
            .map(Value::to_js_string)
            .unwrap_or_default();

        let accessor = match target {
            Value::Object(object) => object.borrow().accessors.get(&property).cloned(),
            Value::HostObject(host) => host.accessor_descriptor(&property)?,
            _ => None,
        };

        let frozen = object_is_frozen(target)?;

        if let Some(accessor) = accessor {
            return Ok(object_accessor_descriptor_value(&accessor, frozen));
        }

        if let Some(value) = object_own_value(target, &property)? {
            return Ok(object_descriptor(
                value,
                object_own_property_is_enumerable(target, &property)?,
                frozen,
            ));
        }

        let _ = budget;
        Ok(Value::Undefined)
    }

    fn call_function(
        &mut self,
        function: Rc<FunctionValue>,
        arguments: Vec<Value>,
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        self.call_function_with_this(function, arguments, Value::Undefined, budget)
    }

    fn call_with_this(
        &mut self,
        callee: Value,
        this_value: Value,
        arguments: Vec<Value>,
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        match callee {
            Value::Function(function) => {
                self.call_function_with_this(function, arguments, this_value, budget)
            }
            Value::NativeFunction(function) => {
                call_native_function(function, arguments, this_value, self, budget)
            }
            other => {
                report_non_callable("Runtime::call_with_this", &other);
                Err(JsError::Type("Value is not callable".into()))
            }
        }
    }

    fn call_function_with_this(
        &mut self,
        function: Rc<FunctionValue>,
        arguments: Vec<Value>,
        this_value: Value,
        budget: &mut usize,
    ) -> Result<Value, JsError> {
        let this_value = if function.global_this_on_undefined
            && matches!(&this_value, Value::Undefined | Value::Null)
        {
            self.global_object
                .as_ref()
                .map(|object| Value::HostObject(object.clone()))
                .unwrap_or(this_value)
        } else {
            this_value
        };

        if self.call_depth >= self.call_depth_limit {
            return Err(JsError::LimitExceeded("call depth"));
        }

        if function.closure.len().saturating_add(1) > self.scope_depth_limit {
            return Err(JsError::LimitExceeded("scope depth"));
        }

        if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
            for (scope_index, scope) in function.closure.iter().enumerate() {
                if let Some(view) = scope.get("e") {
                    if let Ok(binding) = view.cell.try_borrow() {
                        eprintln!(
                            "Katz JS e captured by function: name={:?}, parameters={:?}, next_call_depth={}, closure_scope={}, initialized={}, value_is_undefined={}",
                            function.name,
                            function.parameters,
                            self.call_depth.saturating_add(1),
                            scope_index,
                            binding.initialized,
                            matches!(binding.value, Value::Undefined)
                        );
                    }
                }
            }
        }

        if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some()
            && self.call_depth <= 8
            && !function.parameters.iter().any(|parameter| parameter == "e")
        {
            let captured_undefined_e_scope =
                function
                    .closure
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(scope_index, scope)| {
                        let view = scope.get("e")?;
                        let binding = view.cell.try_borrow().ok()?;

                        (binding.initialized && matches!(&binding.value, Value::Undefined))
                            .then_some(scope_index)
                    });

            if let Some(scope_index) = captured_undefined_e_scope {
                let body_debug = format!("{:?}", function.body);
                let body_preview: String = body_debug.chars().take(3500).collect();

                eprintln!(
                    "Katz JS undefined-e function invocation: name={:?}, parameters={:?}, call_depth={}, closure_scope_count={}, e_scope={scope_index}, argument_count={}, body={body_preview}",
                    function.name,
                    function.parameters,
                    self.call_depth + 1,
                    function.closure.len(),
                    arguments.len()
                );
            }
        }

        let previous_scopes = std::mem::replace(&mut self.scopes, function.closure.clone());
        let previous_call_depth = self.call_depth;
        let binding_limit = self.binding_limit;

        self.call_depth = previous_call_depth.saturating_add(1);
        self.scopes.push(HashMap::new());

        let function_var_scope_index = self.scopes.len() - 1;
        self.function_var_scope_indices
            .push(function_var_scope_index);

        // All fallible setup and execution happen inside this closure.
        let result = (|| {
            if !function.name.is_empty() {
                let self_value = Value::Function(function.clone());
                self.declare(&function.name, self_value, false)?;
            }

            for (index, parameter) in function.parameters.iter().enumerate() {
                let value = arguments.get(index).cloned().unwrap_or(Value::Undefined);

                if parameter == "e" && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                    let kind = match &value {
                        Value::Undefined => "undefined",
                        Value::Null => "null",
                        Value::Boolean(_) => "boolean",
                        Value::Number(_) => "number",
                        Value::String(_) => "string",
                        Value::Function(_) => "function",
                        Value::Object(_) => "object",
                        Value::Array(_) => "array",
                        Value::NativeFunction(_) => "native-function",
                        Value::HostObject(_) => "host-object",
                        Value::ModuleNamespace(_) => "module-namespace",
                    };
                    eprintln!(
                        "Katz JS e binding write: source=parameter, function={:?}, parameter_index={index}, argument_count={}, value_kind={kind}",
                        function.name,
                        arguments.len()
                    );
                }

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

            // Ordinary functions expose their supplied arguments as an
            // indexed, mutable array. A formal parameter named "arguments"
            // takes precedence over this implicit binding.
            if !function.parameters.iter().any(|name| name == "arguments") {
                let arguments_array = Value::array(arguments.clone())?;
                if let Value::Array(array) = &arguments_array {
                    *array.prototype.borrow_mut() = Some(self.array_prototype()?);
                }
                self.declare("arguments", arguments_array, false)?;
            }

            // The receiver is an immutable function-local binding.
            self.declare("this", this_value, true)?;
            self.hoist_function_declarations(&function.body, budget)?;

            self.execute_statements(&function.body, budget)
        })();

        let restored_function_scope = self.function_var_scope_indices.pop();
        debug_assert_eq!(restored_function_scope, Some(function_var_scope_index));

        self.call_depth = previous_call_depth;
        self.scopes = previous_scopes;

        match result? {
            Completion::Normal(_) => Ok(Value::Undefined),
            Completion::Return(value) => Ok(value),
            Completion::Break(label) => Err(invalid_break_completion(label)),
        }
    }

    fn resolve_assignment_target(
        &mut self,
        target: &Expr,
        budget: &mut usize,
    ) -> Result<AssignmentTarget, JsError> {
        match target {
            Expr::Variable(name) => {
                // Lexical/function-local bindings always shadow global-object
                // properties.
                if let Some(binding) = self
                    .scopes
                    .iter()
                    .rev()
                    .find_map(|scope| scope.get(name).cloned())
                {
                    return Ok(AssignmentTarget::Binding(binding));
                }

                if self.global_object_bindings.contains(name) {
                    if let Some(object) = self.global_object.clone() {
                        return Ok(AssignmentTarget::GlobalObjectProperty(object, name.clone()));
                    }
                }

                if let Some(cell) = self.globals.get(name).or_else(|| self.builtins.get(name)) {
                    return Ok(AssignmentTarget::Binding(BindingView {
                        cell: cell.clone(),
                        read_only: false,
                    }));
                }

                if let Some(object) = self.global_object.clone() {
                    if object.has_property(name)? {
                        return Ok(AssignmentTarget::GlobalObjectProperty(object, name.clone()));
                    }
                }

                Err(JsError::Reference(format!("{name} is not defined")))
            }

            Expr::Member(object, property) => {
                let object = self.eval(object, budget)?;
                Ok(AssignmentTarget::Property(object, property.clone()))
            }

            Expr::ComputedMember(object, property) => {
                let object = self.eval(object, budget)?;
                let property_value = self.eval(property, budget)?;
                let property = self.coerce_property_key(&property_value, budget)?;
                Ok(AssignmentTarget::Property(object, property))
            }

            _ => Err(JsError::Syntax("Invalid assignment target".into())),
        }
    }

    fn delete_expression(
        &mut self,
        expression: &Expr,
        budget: &mut usize,
    ) -> Result<bool, JsError> {
        match expression {
            Expr::Group(inner) => self.delete_expression(inner, budget),

            Expr::Variable(name) => {
                let lexical_or_declared = self
                    .scopes
                    .iter()
                    .rev()
                    .any(|scope| scope.contains_key(name))
                    || self.globals.contains_key(name)
                    || self.builtins.contains_key(name)
                    || self.global_object_bindings.contains(name);

                if lexical_or_declared {
                    return Ok(false);
                }

                if let Some(global) = self.global_object.clone() {
                    if global.has_property(name)? {
                        return global.delete(name);
                    }
                }

                Ok(true)
            }

            Expr::Member(object_expression, property) => {
                let object = self.eval(object_expression, budget)?;

                if let Value::HostObject(host) = &object {
                    if self
                        .global_object
                        .as_ref()
                        .is_some_and(|global| Rc::ptr_eq(global, host))
                        && self.global_object_bindings.contains(property)
                    {
                        return Ok(false);
                    }
                }

                delete_property(&object, property)
            }

            Expr::ComputedMember(object_expression, property_expression) => {
                let object = self.eval(object_expression, budget)?;
                let property_value = self.eval(property_expression, budget)?;
                let property = self.coerce_property_key(&property_value, budget)?;

                if let Value::HostObject(host) = &object {
                    if self
                        .global_object
                        .as_ref()
                        .is_some_and(|global| Rc::ptr_eq(global, host))
                        && self.global_object_bindings.contains(&property)
                    {
                        return Ok(false);
                    }
                }

                delete_property(&object, &property)
            }

            _ => {
                self.eval(expression, budget)?;
                Ok(true)
            }
        }
    }

    fn eval(&mut self, expression: &Expr, budget: &mut usize) -> Result<Value, JsError> {
        Self::tick(budget)?;

        match expression {
            Expr::Literal(value) => Ok(value.clone()),
            Expr::Regex(pattern, flags) => make_regexp_value_with_prototype(
                pattern,
                flags,
                Some(self.regexp_prototype.clone()),
                self.array_prototype()?,
            ),

            Expr::Sequence(expressions) => {
                let mut result = Value::Undefined;
                for expression in expressions {
                    result = self.eval(expression, budget)?;
                }
                Ok(result)
            }

            Expr::Object(properties) => {
                let object = Rc::new(RefCell::new(ObjectValue {
                    properties: HashMap::new(),
                    accessors: HashMap::new(),
                    prototype: Some(self.object_prototype.clone()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: HashSet::new(),
                }));

                for property in properties {
                    match property {
                        ObjectProperty::Data(key, expression) => {
                            let value = self.eval(expression, budget)?;
                            let mut state = object.borrow_mut();
                            let exists = state.properties.contains_key(key)
                                || state.accessors.contains_key(key);

                            if !exists
                                && state.properties.len() + state.accessors.len()
                                    >= self.object_property_limit
                            {
                                return Err(JsError::LimitExceeded("object properties"));
                            }

                            state.accessors.remove(key);
                            state.properties.insert(key.clone(), value);
                        }

                        ObjectProperty::Method(key, parameters, body) => {
                            let value = self.eval(
                                &Expr::Function(None, parameters.clone(), body.clone()),
                                budget,
                            )?;

                            let mut state = object.borrow_mut();
                            let exists = state.properties.contains_key(key)
                                || state.accessors.contains_key(key);

                            if !exists
                                && state.properties.len() + state.accessors.len()
                                    >= self.object_property_limit
                            {
                                return Err(JsError::LimitExceeded("object properties"));
                            }

                            state.accessors.remove(key);
                            state.properties.insert(key.clone(), value);
                        }

                        ObjectProperty::Getter(key, body) => {
                            let getter =
                                self.eval(&Expr::Function(None, Vec::new(), body.clone()), budget)?;

                            let mut state = object.borrow_mut();
                            let exists = state.properties.contains_key(key)
                                || state.accessors.contains_key(key);

                            if !exists
                                && state.properties.len() + state.accessors.len()
                                    >= self.object_property_limit
                            {
                                return Err(JsError::LimitExceeded("object properties"));
                            }

                            state.properties.remove(key);
                            let accessor = state.accessors.entry(key.clone()).or_insert(
                                HostAccessorDescriptor {
                                    getter: None,
                                    setter: None,
                                    enumerable: true,
                                    configurable: true,
                                },
                            );
                            accessor.getter = Some(getter);
                        }

                        ObjectProperty::Setter(key, parameter, body) => {
                            let setter = self.eval(
                                &Expr::Function(None, vec![parameter.clone()], body.clone()),
                                budget,
                            )?;

                            let mut state = object.borrow_mut();
                            let exists = state.properties.contains_key(key)
                                || state.accessors.contains_key(key);

                            if !exists
                                && state.properties.len() + state.accessors.len()
                                    >= self.object_property_limit
                            {
                                return Err(JsError::LimitExceeded("object properties"));
                            }

                            state.properties.remove(key);
                            let accessor = state.accessors.entry(key.clone()).or_insert(
                                HostAccessorDescriptor {
                                    getter: None,
                                    setter: None,
                                    enumerable: true,
                                    configurable: true,
                                },
                            );
                            accessor.setter = Some(setter);
                        }
                    }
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
                    holes: RefCell::new(HashSet::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    prototype: RefCell::new(Some(self.array_prototype()?)),
                })))
            }

            Expr::Spread(_) => Err(JsError::Syntax(
                "Spread is only valid in array literals".into(),
            )),

            Expr::Function(name, parameters, body) => {
                Ok(Value::Function(Rc::new(FunctionValue::new(
                    name.clone().unwrap_or_default(),
                    parameters.clone(),
                    body.clone(),
                    self.scopes.clone(),
                    self.object_prototype.clone(),
                ))))
            }

            Expr::Variable(name) => self.read_identifier(name, budget),

            Expr::Member(object_expression, property) => {
                let object = self.eval(object_expression, budget)?;
                if matches!(&object, Value::Undefined | Value::Null)
                    && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some()
                {
                    eprintln!(
                        "Katz JS nullish member receiver: expression={object_expression:?}, property={property:?}, receiver={}",
                        object.to_js_string()
                    );
                }
                self.get_property_with_receiver(&object, property, &object, budget)
            }

            Expr::ComputedMember(object_expression, property_expression) => {
                let object = self.eval(object_expression, budget)?;
                let property_value = self.eval(property_expression, budget)?;
                let property = self.coerce_property_key(&property_value, budget)?;
                if matches!(&object, Value::Undefined | Value::Null)
                    && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some()
                {
                    eprintln!(
                        "Katz JS nullish computed-member receiver: expression={object_expression:?}, property={property:?}, receiver={}",
                        object.to_js_string()
                    );
                }
                self.get_property_with_receiver(&object, &property, &object, budget)
            }

            Expr::Group(expression) => self.eval(expression, budget),

            Expr::OptionalChain(base, segments) => {
                let mut value = self.eval(base, budget)?;

                for segment in segments {
                    Self::tick(budget)?;

                    match segment {
                        ChainSegment::Member { property, optional } => {
                            if *optional && matches!(&value, Value::Null | Value::Undefined) {
                                return Ok(Value::Undefined);
                            }

                            let receiver = value.clone();
                            value = self.get_property_with_receiver(
                                &receiver, property, &receiver, budget,
                            )?;
                        }

                        ChainSegment::ComputedMember { property, optional } => {
                            if *optional && matches!(&value, Value::Null | Value::Undefined) {
                                return Ok(Value::Undefined);
                            }

                            let property_value = self.eval(property, budget)?;
                            let property = self.coerce_property_key(&property_value, budget)?;
                            let receiver = value.clone();
                            value = self.get_property_with_receiver(
                                &receiver, &property, &receiver, budget,
                            )?;
                        }

                        ChainSegment::Call {
                            arguments,
                            optional,
                        } => {
                            if *optional && matches!(&value, Value::Null | Value::Undefined) {
                                return Ok(Value::Undefined);
                            }

                            let mut values = Vec::with_capacity(arguments.len());

                            for argument in arguments {
                                values.push(self.eval(argument, budget)?);
                            }

                            value = match value {
                                Value::Function(function) => {
                                    self.call_function(function, values, budget)?
                                }
                                Value::NativeFunction(function) => call_native_function(
                                    function,
                                    values,
                                    Value::Undefined,
                                    self,
                                    budget,
                                )?,
                                other => {
                                    report_non_callable("optional-chain call", &other);
                                    return Err(JsError::Type("Value is not callable".into()));
                                }
                            };
                        }
                    }
                }

                Ok(value)
            }

            Expr::Conditional(condition, consequent, alternate) => {
                if self.eval(condition, budget)?.is_truthy() {
                    self.eval(consequent, budget)
                } else {
                    self.eval(alternate, budget)
                }
            }

            Expr::CompoundAssign(target, operator, expression) => {
                let target = self.resolve_assignment_target(target, budget)?;

                let previous = match &target {
                    AssignmentTarget::Binding(view) => {
                        let cell = view.cell.borrow();
                        if !cell.initialized {
                            return Err(JsError::Reference(
                                "Cannot access an uninitialized binding".into(),
                            ));
                        }
                        cell.value.clone()
                    }
                    AssignmentTarget::Property(object, property) => {
                        self.get_property_with_receiver(object, property, object, budget)?
                    }
                    AssignmentTarget::GlobalObjectProperty(object, property) => {
                        let receiver = Value::HostObject(object.clone());
                        self.get_property_with_receiver(&receiver, property, &receiver, budget)?
                    }
                };

                let right = self.eval(expression, budget)?;
                let next = match operator {
                    Token::PlusAssign => add_values(previous, right),
                    Token::MinusAssign => Value::Number(previous.to_number() - right.to_number()),
                    Token::StarAssign => Value::Number(previous.to_number() * right.to_number()),
                    Token::SlashAssign => Value::Number(previous.to_number() / right.to_number()),
                    Token::PercentAssign => Value::Number(previous.to_number() % right.to_number()),
                    Token::BitAndAssign => {
                        Value::Number((js_to_int32(&previous) & js_to_int32(&right)) as f64)
                    }
                    Token::BitOrAssign => {
                        Value::Number((js_to_int32(&previous) | js_to_int32(&right)) as f64)
                    }
                    Token::BitXorAssign => {
                        Value::Number((js_to_int32(&previous) ^ js_to_int32(&right)) as f64)
                    }
                    Token::ShiftLeftAssign => {
                        let shift = (js_to_int32(&right) as u32) & 31;
                        Value::Number(js_to_int32(&previous).wrapping_shl(shift) as f64)
                    }
                    Token::ShiftRightAssign => {
                        let shift = (js_to_int32(&right) as u32) & 31;
                        Value::Number((js_to_int32(&previous) >> shift) as f64)
                    }
                    Token::UnsignedShiftRightAssign => {
                        let shift = (js_to_int32(&right) as u32) & 31;
                        Value::Number(((js_to_int32(&previous) as u32) >> shift) as f64)
                    }
                    _ => return Err(JsError::Unsupported("Compound assignment operator".into())),
                };

                match target {
                    AssignmentTarget::Binding(view) => {
                        if view.read_only {
                            return Err(JsError::Type("Assignment to an imported binding".into()));
                        }

                        let mut cell = view.cell.borrow_mut();
                        if !cell.initialized {
                            return Err(JsError::Reference(
                                "Cannot assign to an uninitialized binding".into(),
                            ));
                        }
                        if cell.constant {
                            return Err(JsError::Type("Assignment to constant variable".into()));
                        }
                        cell.value = next.clone();
                    }
                    AssignmentTarget::Property(object, property) => {
                        self.set_property_with_receiver(
                            &object,
                            &property,
                            next.clone(),
                            &object,
                            budget,
                        )?;
                    }
                    AssignmentTarget::GlobalObjectProperty(object, property) => {
                        let receiver = Value::HostObject(object.clone());
                        self.set_property_with_receiver(
                            &receiver,
                            &property,
                            next.clone(),
                            &receiver,
                            budget,
                        )?;
                    }
                }

                Ok(next)
            }

            Expr::Assign(target, expression) => {
                let assigns_e = matches!(
                    target.as_ref(),
                    Expr::Variable(name) if name == "e"
                );
                let target = self.resolve_assignment_target(target, budget)?;
                let value = self.eval(expression, budget)?;

                if assigns_e && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                    eprintln!(
                        "Katz JS e binding write: source=assignment, call_depth={}, value_kind={}",
                        self.call_depth,
                        match &value {
                            Value::Undefined => "undefined",
                            Value::Null => "null",
                            Value::Boolean(_) => "boolean",
                            Value::Number(_) => "number",
                            Value::String(_) => "string",
                            Value::Function(_) => "function",
                            Value::Object(_) => "object",
                            Value::Array(_) => "array",
                            Value::NativeFunction(_) => "native-function",
                            Value::HostObject(_) => "host-object",
                            Value::ModuleNamespace(_) => "module-namespace",
                        }
                    );
                }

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
                        self.set_property_with_receiver(
                            &object,
                            &property,
                            value.clone(),
                            &object,
                            budget,
                        )?;
                    }

                    AssignmentTarget::GlobalObjectProperty(object, property) => {
                        let receiver = Value::HostObject(object.clone());
                        self.set_property_with_receiver(
                            &receiver,
                            &property,
                            value.clone(),
                            &receiver,
                            budget,
                        )?;
                    }
                }

                Ok(value)
            }

            Expr::Update(target, delta, prefix) => {
                let target = self.resolve_assignment_target(target, budget)?;

                let previous = match target {
                    AssignmentTarget::Binding(binding) => {
                        if binding.read_only {
                            return Err(JsError::Type("Assignment to an imported binding".into()));
                        }

                        let mut cell = binding.cell.borrow_mut();

                        if !cell.initialized {
                            return Err(JsError::Reference(
                                "Cannot access an uninitialized binding".into(),
                            ));
                        }

                        if cell.constant {
                            return Err(JsError::Type("Assignment to constant variable".into()));
                        }

                        let previous = cell.value.clone();
                        cell.value = Value::Number(previous.to_number() + *delta as f64);
                        previous
                    }

                    AssignmentTarget::Property(object, property) => {
                        let previous =
                            self.get_property_with_receiver(&object, &property, &object, budget)?;
                        let next = Value::Number(previous.to_number() + *delta as f64);
                        self.set_property_with_receiver(&object, &property, next, &object, budget)?;
                        previous
                    }

                    AssignmentTarget::GlobalObjectProperty(object, property) => {
                        let receiver = Value::HostObject(object.clone());
                        let previous = self
                            .get_property_with_receiver(&receiver, &property, &receiver, budget)?;
                        let next = Value::Number(previous.to_number() + *delta as f64);
                        self.set_property_with_receiver(
                            &receiver, &property, next, &receiver, budget,
                        )?;
                        previous
                    }
                };

                if *prefix {
                    Ok(Value::Number(previous.to_number() + *delta as f64))
                } else {
                    Ok(previous)
                }
            }

            Expr::Unary(operator, expression) => {
                if *operator == Token::Delete {
                    return Ok(Value::Boolean(self.delete_expression(expression, budget)?));
                }

                if *operator == Token::Void {
                    self.eval(expression, budget)?;
                    return Ok(Value::Undefined);
                }

                if *operator == Token::Typeof {
                    let mut target = expression.as_ref();
                    while let Expr::Group(inner) = target {
                        target = inner;
                    }

                    if let Expr::Variable(name) = target {
                        if !self.has_identifier(name)? {
                            return Ok(Value::String("undefined".into()));
                        }
                    }
                }

                let value = self.eval(expression, budget)?;

                match operator {
                    Token::Bang => Ok(Value::Boolean(!value.is_truthy())),
                    Token::Minus => Ok(Value::Number(-value.to_number())),
                    Token::Plus => Ok(Value::Number(value.to_number())),
                    Token::BitNot => Ok(Value::Number((!js_to_int32(&value)) as f64)),
                    Token::Typeof => Ok(Value::String(js_typeof(&value).into())),
                    _ => Err(JsError::Unsupported("Unary operator".into())),
                }
            }

            Expr::Call(callee, arguments) => {
                // Preserve the receiver when a call target is a property
                // reference. Evaluate the receiver and computed key once.
                let callee_expression = callee.clone();
                let (callee, this_value) = match callee.as_ref() {
                    Expr::Member(receiver_expression, property) => {
                        let receiver = self.eval(receiver_expression, budget)?;
                        if matches!(&receiver, Value::Undefined | Value::Null)
                            && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some()
                        {
                            eprintln!(
                                "Katz JS nullish call receiver: expression={receiver_expression:?}, property={property:?}, callee={callee_expression:?}, receiver={}",
                                receiver.to_js_string()
                            );
                        }
                        let callee = self
                            .get_property_with_receiver(&receiver, property, &receiver, budget)?;
                        (callee, receiver)
                    }
                    Expr::ComputedMember(receiver_expression, property_expression) => {
                        let receiver = self.eval(receiver_expression, budget)?;
                        let property_value = self.eval(property_expression, budget)?;
                        let property = self.coerce_property_key(&property_value, budget)?;
                        if matches!(&receiver, Value::Undefined | Value::Null)
                            && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some()
                        {
                            eprintln!(
                                "Katz JS nullish computed-call receiver: expression={receiver_expression:?}, property={property:?}, callee={callee_expression:?}, receiver={}",
                                receiver.to_js_string()
                            );
                        }
                        let callee = self
                            .get_property_with_receiver(&receiver, &property, &receiver, budget)?;
                        (callee, receiver)
                    }
                    _ => (self.eval(callee, budget)?, Value::Undefined),
                };

                let mut values = Vec::with_capacity(arguments.len());

                for argument in arguments {
                    values.push(self.eval(argument, budget)?);
                }

                match callee {
                    Value::Function(function) => {
                        self.call_function_with_this(function, values, this_value, budget)
                    }
                    Value::NativeFunction(function) => {
                        if function.name == "create"
                            && matches!(values.first(), Some(Value::Undefined))
                            && std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some()
                        {
                            let argument = arguments
                                .first()
                                .map(|expression| format!("{expression:?}"))
                                .unwrap_or_else(|| "<missing>".to_owned());
                            eprintln!(
                                "Katz JS Object.create undefined prototype: argument={argument}; call={callee_expression:?}"
                            );
                        }

                        call_native_function(function, values, this_value, self, budget)
                    }
                    other => {
                        report_non_callable("Expr::Call", &other);
                        if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                            if matches!(
                                callee_expression.as_ref(),
                                Expr::Variable(name) if name == "e"
                            ) {
                                let value_kind = |value: &Value| match value {
                                    Value::Undefined => "undefined",
                                    Value::Null => "null",
                                    Value::Boolean(_) => "boolean",
                                    Value::Number(_) => "number",
                                    Value::String(_) => "string",
                                    Value::Function(_) => "function",
                                    Value::Object(_) => "object",
                                    Value::Array(_) => "array",
                                    Value::NativeFunction(_) => "native-function",
                                    Value::HostObject(_) => "host-object",
                                    Value::ModuleNamespace(_) => "module-namespace",
                                };

                                eprintln!(
                                    "Katz JS callable identifier trace: name=e, call_depth={}, scope_count={}, global_object_binding={}",
                                    self.call_depth,
                                    self.scopes.len(),
                                    self.global_object_bindings.contains("e")
                                );

                                for (scope_index, scope) in self.scopes.iter().enumerate().rev() {
                                    if let Some(view) = scope.get("e") {
                                        match view.cell.try_borrow() {
                                            Ok(binding) => eprintln!(
                                                "Katz JS callable identifier scope: index={scope_index}, initialized={}, constant={}, value_kind={}",
                                                binding.initialized,
                                                binding.constant,
                                                value_kind(&binding.value)
                                            ),
                                            Err(_) => eprintln!(
                                                "Katz JS callable identifier scope: index={scope_index}, borrow=busy"
                                            ),
                                        }
                                    }
                                }

                                for (label, bindings) in
                                    [("global", &self.globals), ("builtin", &self.builtins)]
                                {
                                    if let Some(cell) = bindings.get("e") {
                                        match cell.try_borrow() {
                                            Ok(binding) => eprintln!(
                                                "Katz JS callable identifier binding: source={label}, initialized={}, constant={}, value_kind={}",
                                                binding.initialized,
                                                binding.constant,
                                                value_kind(&binding.value)
                                            ),
                                            Err(_) => eprintln!(
                                                "Katz JS callable identifier binding: source={label}, borrow=busy"
                                            ),
                                        }
                                    }
                                }

                                if let Some(object) = &self.global_object {
                                    eprintln!(
                                        "Katz JS callable identifier global property: exists={}",
                                        object.has_property("e").unwrap_or(false)
                                    );
                                }
                            }

                            if matches!(
                                callee_expression.as_ref(),
                                Expr::Member(_, property) if property == "getContext"
                            ) {
                                let receiver_type = match &this_value {
                                    Value::Undefined => "undefined",
                                    Value::Null => "null",
                                    Value::Boolean(_) => "boolean",
                                    Value::Number(_) => "number",
                                    Value::String(_) => "string",
                                    Value::Function(_) => "function",
                                    Value::Object(_) => "object",
                                    Value::Array(_) => "array",
                                    Value::NativeFunction(_) => "native-function",
                                    Value::HostObject(host) => host.host_type_name(),
                                    Value::ModuleNamespace(_) => "module-namespace",
                                };
                                let requested_context = values
                                    .first()
                                    .map(Value::to_js_string)
                                    .unwrap_or_else(|| "<no argument>".to_owned());
                                eprintln!(
                                    "Katz JS missing getContext: receiver_type={receiver_type}, requested={requested_context:?}"
                                );
                            }
                            eprintln!("Katz JS non-callable expression: {callee_expression:?}");
                        }
                        Err(JsError::Type("Value is not callable".into()))
                    }
                }
            }

            Expr::New(callee, arguments) => {
                let callee_expression = callee.clone();
                let callee = self.eval(callee, budget)?;

                if !is_constructor_value(&callee) {
                    if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                        eprintln!(
                            "Katz JS non-constructor: expression={callee_expression:?}; value={callee:?}"
                        );
                    }
                    return Err(JsError::Type("Value is not a constructor".into()));
                }

                let mut values = Vec::with_capacity(arguments.len());
                for argument in arguments {
                    values.push(self.eval(argument, budget)?);
                }

                construct_value(callee, values, self, budget)
            }

            Expr::Binary(left_expression, operator, right_expression) => {
                let left = self.eval(left_expression, budget)?;

                if *operator == Token::And && !left.is_truthy() {
                    return Ok(left);
                }

                if *operator == Token::Or && left.is_truthy() {
                    return Ok(left);
                }

                if *operator == Token::NullishCoalescing
                    && !matches!(&left, Value::Null | Value::Undefined)
                {
                    return Ok(left);
                }

                let right = self.eval(right_expression, budget)?;

                match operator {
                    Token::Plus => Ok(add_values(left, right)),

                    Token::Minus => Ok(Value::Number(left.to_number() - right.to_number())),
                    Token::Star => Ok(Value::Number(left.to_number() * right.to_number())),
                    Token::Slash => Ok(Value::Number(left.to_number() / right.to_number())),
                    Token::Percent => Ok(Value::Number(left.to_number() % right.to_number())),
                    Token::BitAnd => Ok(Value::Number(
                        (js_to_int32(&left) & js_to_int32(&right)) as f64,
                    )),
                    Token::BitOr => Ok(Value::Number(
                        (js_to_int32(&left) | js_to_int32(&right)) as f64,
                    )),
                    Token::BitXor => Ok(Value::Number(
                        (js_to_int32(&left) ^ js_to_int32(&right)) as f64,
                    )),
                    Token::ShiftLeft => {
                        let shift = (js_to_int32(&right) as u32) & 31;
                        Ok(Value::Number(js_to_int32(&left).wrapping_shl(shift) as f64))
                    }
                    Token::ShiftRight => {
                        let shift = (js_to_int32(&right) as u32) & 31;
                        Ok(Value::Number((js_to_int32(&left) >> shift) as f64))
                    }
                    Token::UnsignedShiftRight => {
                        let shift = (js_to_int32(&right) as u32) & 31;
                        Ok(Value::Number(((js_to_int32(&left) as u32) >> shift) as f64))
                    }
                    Token::Less => Ok(Value::Boolean(left.to_number() < right.to_number())),
                    Token::LessEqual => Ok(Value::Boolean(left.to_number() <= right.to_number())),
                    Token::Greater => Ok(Value::Boolean(left.to_number() > right.to_number())),
                    Token::GreaterEqual => {
                        Ok(Value::Boolean(left.to_number() >= right.to_number()))
                    }
                    Token::In => {
                        if !is_object_like(&right) {
                            if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                                eprintln!(
                                    "Katz JS invalid 'in' operands: left_expr={left_expression:?}, right_expr={right_expression:?}, left_value={left:?}, right_value={right:?}"
                                );
                            }
                            return Err(JsError::Type(
                                "Right operand of 'in' must be an object".into(),
                            ));
                        }

                        let property = self.coerce_property_key(&left, budget)?;
                        let present = has_property(&right, &property)?;

                        if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some()
                            && right.to_js_string().contains("sharedUi")
                        {
                            let left_details = match &left {
                                Value::Object(object) => {
                                    let object = object.borrow();
                                    format!(
                                        "own_values={:?}, accessors={:?}, prototype_keys={:?}",
                                        object
                                            .properties
                                            .iter()
                                            .map(|(key, value)| (key.clone(), value.to_js_string()))
                                            .collect::<Vec<_>>(),
                                        object.accessors.keys().collect::<Vec<_>>(),
                                        object.prototype.as_ref().and_then(|prototype| {
                                            if let Value::Object(prototype) = prototype {
                                                Some(
                                                    prototype
                                                        .borrow()
                                                        .properties
                                                        .keys()
                                                        .cloned()
                                                        .collect::<Vec<_>>(),
                                                )
                                            } else {
                                                None
                                            }
                                        })
                                    )
                                }
                                _ => format!("{left:?}"),
                            };

                            let right_details = match &right {
                                Value::Array(array) => {
                                    let own_keys = array
                                        .properties
                                        .borrow()
                                        .keys()
                                        .cloned()
                                        .collect::<Vec<_>>();

                                    let prototype = array.prototype.borrow().clone();
                                    let prototype_details = match prototype {
                                        Some(Value::Object(prototype)) => {
                                            let prototype = prototype.borrow();
                                            format!(
                                                "array_prototype_keys={:?}, array_prototype_has_key={}",
                                                prototype.properties.keys().collect::<Vec<_>>(),
                                                prototype.properties.contains_key(&property)
                                                    || prototype.accessors.contains_key(&property)
                                            )
                                        }
                                        Some(other) => {
                                            format!("array_prototype={other:?}")
                                        }
                                        None => "array_prototype=None".to_owned(),
                                    };

                                    format!("array_own_keys={own_keys:?}, {prototype_details}")
                                }
                                _ => format!("{right:?}"),
                            };

                            eprintln!(
                                "Katz JS sharedUi in-check: left_expr={left_expression:?}, right_expr={right_expression:?}, left_details={left_details}, property_key={property:?}, right_details={right_details}, right={right:?}, present={present}"
                            );
                        }

                        Ok(Value::Boolean(present))
                    }
                    Token::Instanceof => {
                        if !matches!(&right, Value::Function(_) | Value::NativeFunction(_)) {
                            return Err(JsError::Type(
                                "Right operand of 'instanceof' must be a function".into(),
                            ));
                        }

                        Ok(Value::Boolean(instance_of(&left, &right)?))
                    }
                    Token::Equal => Ok(Value::Boolean(abstract_equal(&left, &right))),
                    Token::StrictEqual => Ok(Value::Boolean(left == right)),
                    Token::NotEqual => Ok(Value::Boolean(!abstract_equal(&left, &right))),
                    Token::StrictNotEqual => Ok(Value::Boolean(left != right)),
                    Token::And | Token::Or | Token::NullishCoalescing => Ok(right),
                    _ => Err(JsError::Unsupported("Binary operator".into())),
                }
            }
        }
    }
}

fn is_primitive_value(value: &Value) -> bool {
    matches!(
        value,
        Value::Undefined | Value::Null | Value::Boolean(_) | Value::Number(_) | Value::String(_)
    )
}

/// Implements JavaScript-style abstract equality for the primitive values
/// and default object-to-primitive conversions supported by this runtime.
fn abstract_equal(left: &Value, right: &Value) -> bool {
    if left == right {
        return true;
    }

    match (left, right) {
        (Value::Null, Value::Undefined) | (Value::Undefined, Value::Null) => true,

        (Value::Number(number), Value::String(string)) => *number == parse_js_number_string(string),
        (Value::String(string), Value::Number(number)) => parse_js_number_string(string) == *number,

        (Value::Boolean(value), other) => {
            abstract_equal(&Value::Number(if *value { 1.0 } else { 0.0 }), other)
        }
        (other, Value::Boolean(value)) => {
            abstract_equal(other, &Value::Number(if *value { 1.0 } else { 0.0 }))
        }

        (object, primitive) if !is_primitive_value(object) && is_primitive_value(primitive) => {
            abstract_equal(&Value::String(object.to_js_string()), primitive)
        }
        (primitive, object) if is_primitive_value(primitive) && !is_primitive_value(object) => {
            abstract_equal(primitive, &Value::String(object.to_js_string()))
        }

        _ => false,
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
            | "delete"
            | "try"
            | "catch"
            | "finally"
            | "throw"
    )
}

fn array_shift(array: &ArrayValue) -> Result<Value, JsError> {
    if array.frozen.get() {
        return Err(JsError::Type("Cannot modify a frozen array".into()));
    }
    let mut elements = array.elements.borrow_mut();
    let mut holes = array.holes.borrow_mut();

    if elements.is_empty() {
        return Ok(Value::Undefined);
    }

    let first_is_hole = holes.remove(&0);
    let first = if first_is_hole {
        Value::Undefined
    } else {
        elements.first().cloned().unwrap_or(Value::Undefined)
    };

    elements.remove(0);

    let shifted_holes = holes
        .iter()
        .copied()
        .filter(|index| *index > 0)
        .map(|index| index - 1)
        .collect();
    *holes = shifted_holes;

    Ok(first)
}

fn to_integer_or_infinity(value: &Value) -> f64 {
    let number = value.to_number();
    if number.is_nan() || number == 0.0 {
        0.0
    } else {
        number.trunc()
    }
}

fn array_index_of(array: &ArrayValue, arguments: &[Value]) -> Result<Value, JsError> {
    let needle = arguments.first().cloned().unwrap_or(Value::Undefined);
    let length = array.elements.borrow().len();
    let from_index = arguments.get(1).map(to_integer_or_infinity).unwrap_or(0.0);

    let start = if from_index < 0.0 {
        (length as f64 + from_index).max(0.0) as usize
    } else {
        from_index.min(length as f64) as usize
    };

    let elements = array.elements.borrow();
    let holes = array.holes.borrow();

    for index in start..length {
        if holes.contains(&index) {
            continue;
        }

        if elements.get(index).is_some_and(|value| *value == needle) {
            return Ok(Value::Number(index as f64));
        }
    }

    Ok(Value::Number(-1.0))
}

fn array_splice(array: &ArrayValue, arguments: &[Value]) -> Result<Value, JsError> {
    if array.frozen.get() {
        return Err(JsError::Type("Cannot modify a frozen array".into()));
    }

    let old_elements = array.elements.borrow().clone();
    let old_holes = array.holes.borrow().clone();
    let length = old_elements.len();

    if length > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("array length"));
    }

    fn normalize_start(index: f64, length: usize) -> usize {
        if index.is_nan() {
            0
        } else if index < 0.0 {
            (length as f64 + index).max(0.0) as usize
        } else {
            index.min(length as f64) as usize
        }
    }

    let relative_start = arguments.first().map(to_integer_or_infinity).unwrap_or(0.0);
    let start = normalize_start(relative_start, length);

    // splice() with no arguments removes nothing; splice(start) removes
    // everything from start onward. An explicit undefined deleteCount is 0.
    let delete_count = if arguments.is_empty() {
        0
    } else if arguments.len() == 1 {
        length - start
    } else {
        let requested = to_integer_or_infinity(&arguments[1]);
        if requested.is_nan() || requested <= 0.0 {
            0
        } else {
            requested.min((length - start) as f64) as usize
        }
    };

    let end = start + delete_count;
    let inserted = arguments.get(2..).unwrap_or_default();
    let new_length = length
        .checked_sub(delete_count)
        .and_then(|remaining| remaining.checked_add(inserted.len()))
        .ok_or(JsError::LimitExceeded("array length"))?;

    if new_length > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("array length"));
    }

    // Build the removed array separately, translating its sparse holes.
    let removed_elements = old_elements[start..end].to_vec();
    let removed_holes: HashSet<usize> = old_holes
        .iter()
        .filter(|index| **index >= start && **index < end)
        .map(|index| index - start)
        .collect();

    // Rebuild the receiver so insertion/deletion also shifts hole positions.
    let mut new_elements = Vec::with_capacity(new_length);
    new_elements.extend_from_slice(&old_elements[..start]);
    new_elements.extend(inserted.iter().cloned());
    new_elements.extend_from_slice(&old_elements[end..]);

    let mut new_holes = HashSet::new();
    for index in old_holes {
        if index < start {
            new_holes.insert(index);
        } else if index >= end && index < length {
            new_holes.insert(index - delete_count + inserted.len());
        }
    }

    *array.elements.borrow_mut() = new_elements;
    *array.holes.borrow_mut() = new_holes;

    Ok(Value::Array(Rc::new(ArrayValue {
        elements: RefCell::new(removed_elements),
        properties: RefCell::new(HashMap::new()),
        holes: RefCell::new(removed_holes),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        prototype: RefCell::new(array.prototype.borrow().clone()),
    })))
}

fn array_slice(array: &ArrayValue, arguments: &[Value]) -> Result<Value, JsError> {
    let source_elements = array.elements.borrow();
    let source_holes = array.holes.borrow();
    let length = source_elements.len();

    if length > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("array length"));
    }

    fn normalize_index(index: f64, length: usize) -> usize {
        if index.is_nan() {
            0
        } else if index < 0.0 {
            (length as f64 + index).max(0.0) as usize
        } else {
            index.min(length as f64) as usize
        }
    }

    let relative_start = arguments
        .first()
        .filter(|value| !matches!(value, Value::Undefined))
        .map(to_integer_or_infinity)
        .unwrap_or(0.0);

    let relative_end = arguments
        .get(1)
        .filter(|value| !matches!(value, Value::Undefined))
        .map(to_integer_or_infinity)
        .unwrap_or(length as f64);

    let start = normalize_index(relative_start, length);
    let end = normalize_index(relative_end, length).max(start);
    let result_length = end - start;

    if result_length > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("array length"));
    }

    let mut elements = Vec::with_capacity(result_length);
    let mut holes = HashSet::new();

    for source_index in start..end {
        let result_index = source_index - start;
        elements.push(
            source_elements
                .get(source_index)
                .cloned()
                .unwrap_or(Value::Undefined),
        );

        if source_holes.contains(&source_index) {
            holes.insert(result_index);
        }
    }

    Ok(Value::Array(Rc::new(ArrayValue {
        elements: RefCell::new(elements),
        properties: RefCell::new(HashMap::new()),
        holes: RefCell::new(holes),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        prototype: RefCell::new(array.prototype.borrow().clone()),
    })))
}

fn array_concat(array: &ArrayValue, arguments: &[Value]) -> Result<Value, JsError> {
    fn append_array(
        output: &mut Vec<Value>,
        output_holes: &mut HashSet<usize>,
        source: &ArrayValue,
    ) -> Result<(), JsError> {
        let elements = source.elements.borrow();
        let holes = source.holes.borrow();
        let offset = output.len();
        let new_length = offset
            .checked_add(elements.len())
            .ok_or(JsError::LimitExceeded("array length"))?;

        if new_length > MAX_ARRAY_LENGTH {
            return Err(JsError::LimitExceeded("array length"));
        }

        output.extend(elements.iter().cloned());
        output_holes.extend(
            holes
                .iter()
                .filter(|index| **index < elements.len())
                .map(|index| offset + index),
        );
        Ok(())
    }

    let mut elements = Vec::new();
    let mut holes = HashSet::new();

    // The receiver is always copied as the first array segment.
    append_array(&mut elements, &mut holes, array)?;

    // Array arguments are flattened one level; other values are appended.
    for argument in arguments {
        match argument {
            Value::Array(other) => append_array(&mut elements, &mut holes, other)?,
            value => {
                if elements.len() >= MAX_ARRAY_LENGTH {
                    return Err(JsError::LimitExceeded("array length"));
                }
                elements.push(value.clone());
            }
        }
    }

    Ok(Value::Array(Rc::new(ArrayValue {
        elements: RefCell::new(elements),
        properties: RefCell::new(HashMap::new()),
        holes: RefCell::new(holes),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        prototype: RefCell::new(array.prototype.borrow().clone()),
    })))
}

fn compare_array_sort_values(
    left: &Value,
    right: &Value,
    comparator: &Value,
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<std::cmp::Ordering, JsError> {
    Runtime::tick(budget)?;

    if matches!(comparator, Value::Undefined) {
        return Ok(left.to_js_string().cmp(&right.to_js_string()));
    }

    let result = runtime.call_with_this(
        comparator.clone(),
        Value::Undefined,
        vec![left.clone(), right.clone()],
        budget,
    )?;

    let number = result.to_number();

    if number.is_nan() || number == 0.0 {
        Ok(std::cmp::Ordering::Equal)
    } else if number < 0.0 {
        Ok(std::cmp::Ordering::Less)
    } else {
        Ok(std::cmp::Ordering::Greater)
    }
}

/// Stable bottom-up merge sort. Comparator errors propagate without
/// allowing a Rust comparator panic or committing a partial sort.
fn stable_sort_array_values(
    values: &mut Vec<Value>,
    comparator: &Value,
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<(), JsError> {
    let length = values.len();

    if length < 2 {
        return Ok(());
    }

    let mut source = values.clone();
    let mut destination = vec![Value::Undefined; length];
    let mut width = 1usize;

    while width < length {
        let mut start = 0usize;

        while start < length {
            let middle = start.saturating_add(width).min(length);
            let end = middle.saturating_add(width).min(length);

            let mut left = start;
            let mut right = middle;
            let mut output = start;

            while left < middle && right < end {
                let ordering = compare_array_sort_values(
                    &source[left],
                    &source[right],
                    comparator,
                    runtime,
                    budget,
                )?;

                if ordering != std::cmp::Ordering::Greater {
                    destination[output] = source[left].clone();
                    left += 1;
                } else {
                    destination[output] = source[right].clone();
                    right += 1;
                }

                output += 1;
            }

            while left < middle {
                destination[output] = source[left].clone();
                left += 1;
                output += 1;
            }

            while right < end {
                destination[output] = source[right].clone();
                right += 1;
                output += 1;
            }

            start = end;
        }

        std::mem::swap(&mut source, &mut destination);
        width = width.saturating_mul(2);
    }

    *values = source;
    Ok(())
}

fn array_sort(
    array: &Rc<ArrayValue>,
    arguments: &[Value],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    let comparator = arguments.first().cloned().unwrap_or(Value::Undefined);

    if !matches!(
        comparator,
        Value::Undefined | Value::Function(_) | Value::NativeFunction(_)
    ) {
        return Err(JsError::Type(
            "Array sort comparator must be callable or undefined".into(),
        ));
    }

    if array.frozen.get() {
        return Err(JsError::Type("Cannot modify a frozen array".into()));
    }

    let initial_length = array.elements.borrow().len();

    if initial_length > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("array length"));
    }

    let mut sortable_values = Vec::with_capacity(initial_length);
    let mut undefined_count = 0usize;

    {
        let elements = array.elements.borrow();
        let holes = array.holes.borrow();

        for index in 0..initial_length {
            if holes.contains(&index) {
                continue;
            }

            match elements.get(index) {
                Some(Value::Undefined) => undefined_count += 1,
                Some(value) => sortable_values.push(value.clone()),
                None => {}
            }
        }
    }

    // Sort a separate buffer so a comparator exception does not leave
    // a partially sorted receiver.
    stable_sort_array_values(&mut sortable_values, &comparator, runtime, budget)?;

    let sorted_count = sortable_values.len();
    let undefined_end = sorted_count + undefined_count;

    {
        let mut elements = array.elements.borrow_mut();

        if elements.len() < initial_length {
            elements.resize(initial_length, Value::Undefined);
        }

        for (index, value) in sortable_values.into_iter().enumerate() {
            elements[index] = value;
        }

        for index in sorted_count..initial_length {
            elements[index] = Value::Undefined;
        }
    }

    {
        let mut holes = array.holes.borrow_mut();
        holes.retain(|index| *index >= initial_length);
        holes.extend(undefined_end..initial_length);
    }

    Ok(Value::Array(array.clone()))
}

fn string_char_at(string: &str, arguments: &[Value]) -> Value {
    let requested_index = arguments.first().map(Value::to_number).unwrap_or(0.0);

    // ToIntegerOrInfinity converts NaN and either zero to positive zero.
    let index = if requested_index.is_nan() {
        0.0
    } else {
        requested_index.trunc()
    };

    if !index.is_finite() || index < 0.0 {
        return Value::String(String::new());
    }

    string
        .chars()
        .nth(index as usize)
        .map(|character| Value::String(character.to_string()))
        .unwrap_or_else(|| Value::String(String::new()))
}

fn string_char_code_at(string: &str, arguments: &[Value]) -> Value {
    let requested_index = arguments.first().map(Value::to_number).unwrap_or(0.0);

    let index = if requested_index.is_nan() {
        0.0
    } else {
        requested_index.trunc()
    };

    if !index.is_finite() || index < 0.0 {
        return Value::Number(f64::NAN);
    }

    string
        .chars()
        .nth(index as usize)
        .map(|character| Value::Number(character as u32 as f64))
        .unwrap_or_else(|| Value::Number(f64::NAN))
}

fn string_index_of(string: &str, arguments: &[Value]) -> Value {
    let needle = arguments
        .first()
        .map(Value::to_js_string)
        .unwrap_or_else(|| "undefined".to_owned());

    let length = string.chars().count();
    let from_index = arguments.get(1).map(to_integer_or_infinity).unwrap_or(0.0);

    let start = if from_index < 0.0 {
        0
    } else if !from_index.is_finite() {
        length
    } else {
        (from_index as usize).min(length)
    };

    let byte_start = string
        .char_indices()
        .nth(start)
        .map(|(byte_index, _)| byte_index)
        .unwrap_or(string.len());

    match string[byte_start..].find(&needle) {
        Some(relative_byte_index) => {
            let absolute_byte_index = byte_start + relative_byte_index;
            Value::Number(string[..absolute_byte_index].chars().count() as f64)
        }
        None => Value::Number(-1.0),
    }
}

fn string_last_index_of(string: &str, arguments: &[Value]) -> Value {
    let needle = arguments
        .first()
        .map(Value::to_js_string)
        .unwrap_or_else(|| "undefined".to_owned());

    let length = string.chars().count();

    // An omitted or explicitly undefined position means +Infinity.
    let position = match arguments.get(1) {
        None | Some(Value::Undefined) => length as f64,
        Some(value) => to_integer_or_infinity(value),
    };

    let start = if position < 0.0 {
        0
    } else if !position.is_finite() {
        length
    } else {
        (position as usize).min(length)
    };

    if needle.is_empty() {
        return Value::Number(start as f64);
    }

    // Follow this runtime's existing String indexing convention:
    // indices count Unicode scalar values rather than UTF-16 code units.
    let mut index = length;
    for (byte_index, _) in string.char_indices().rev() {
        index -= 1;
        if index <= start && string[byte_index..].starts_with(&needle) {
            return Value::Number(index as f64);
        }
    }

    Value::Number(-1.0)
}

fn string_slice(string: &str, arguments: &[Value]) -> Value {
    let length = string.chars().count();

    let start = arguments.first().map(to_integer_or_infinity).unwrap_or(0.0);

    let end = match arguments.get(1) {
        None | Some(Value::Undefined) => length as f64,
        Some(value) => to_integer_or_infinity(value),
    };

    let normalize = |index: f64| -> usize {
        if index.is_nan() || index == 0.0 || index == f64::NEG_INFINITY {
            0
        } else if index < 0.0 {
            ((length as f64 + index).max(0.0) as usize).min(length)
        } else if index == f64::INFINITY {
            length
        } else {
            (index.min(length as f64) as usize).min(length)
        }
    };

    let start_index = normalize(start);
    let end_index = normalize(end);

    if end_index <= start_index {
        return Value::String(String::new());
    }

    let byte_offset = |index: usize| {
        string
            .char_indices()
            .nth(index)
            .map(|(byte_index, _)| byte_index)
            .unwrap_or(string.len())
    };

    Value::String(string[byte_offset(start_index)..byte_offset(end_index)].to_owned())
}

fn string_substring(string: &str, arguments: &[Value]) -> Value {
    let length = string.chars().count();

    let start = arguments.first().map(to_integer_or_infinity).unwrap_or(0.0);

    let end = match arguments.get(1) {
        None | Some(Value::Undefined) => length as f64,
        Some(value) => to_integer_or_infinity(value),
    };

    let normalize = |index: f64| -> usize {
        if index.is_nan() || index <= 0.0 {
            0
        } else if index == f64::INFINITY {
            length
        } else {
            (index.min(length as f64) as usize).min(length)
        }
    };

    let mut start_index = normalize(start);
    let mut end_index = normalize(end);

    if start_index > end_index {
        std::mem::swap(&mut start_index, &mut end_index);
    }

    let byte_offset = |index: usize| {
        string
            .char_indices()
            .nth(index)
            .map(|(byte_index, _)| byte_index)
            .unwrap_or(string.len())
    };

    Value::String(string[byte_offset(start_index)..byte_offset(end_index)].to_owned())
}

fn array_index(property: &str) -> Option<usize> {
    let index = property.parse::<usize>().ok()?;

    if index.to_string() == property {
        Some(index)
    } else {
        None
    }
}

fn js_typeof(value: &Value) -> &'static str {
    match value {
        Value::Undefined => "undefined",
        Value::Null => "object",
        Value::Boolean(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Function(_) | Value::NativeFunction(_) => "function",
        Value::Object(_) | Value::Array(_) | Value::HostObject(_) | Value::ModuleNamespace(_) => {
            "object"
        }
    }
}

fn enumerable_property_keys(value: &Value, property_limit: usize) -> Result<Vec<String>, JsError> {
    fn append_key(
        key: String,
        seen: &mut HashSet<String>,
        output: &mut Vec<String>,
        limit: usize,
    ) -> Result<(), JsError> {
        if seen.insert(key.clone()) {
            if output.len() >= limit {
                return Err(JsError::LimitExceeded("for-in properties"));
            }
            output.push(key);
        }
        Ok(())
    }

    fn collect(
        value: &Value,
        seen: &mut HashSet<String>,
        output: &mut Vec<String>,
        limit: usize,
        depth: usize,
    ) -> Result<(), JsError> {
        if depth > MAX_PROTOTYPE_CHAIN_DEPTH {
            return Err(JsError::LimitExceeded("prototype chain depth"));
        }

        match value {
            Value::Object(object) => {
                let (mut keys, prototype) = {
                    let object = object.borrow();
                    let mut keys = object
                        .properties
                        .keys()
                        .filter(|key| !object.non_enumerable.contains(*key))
                        .cloned()
                        .collect::<Vec<_>>();
                    keys.extend(
                        object
                            .accessors
                            .iter()
                            .filter(|(_, descriptor)| descriptor.enumerable)
                            .map(|(key, _)| key.clone()),
                    );
                    (keys, object.prototype.clone())
                };
                keys.sort();
                for key in keys {
                    append_key(key, seen, output, limit)?;
                }

                if let Some(prototype) = prototype {
                    collect(&prototype, seen, output, limit, depth + 1)?;
                }
            }

            Value::Array(array) => {
                let length = array.elements.borrow().len();
                if length > limit.saturating_sub(output.len()) {
                    return Err(JsError::LimitExceeded("for-in properties"));
                }

                let holes = array.holes.borrow();
                for index in 0..length {
                    if !holes.contains(&index) {
                        append_key(index.to_string(), seen, output, limit)?;
                    }
                }

                let non_enumerable = array.non_enumerable.borrow();
                let mut keys = array
                    .properties
                    .borrow()
                    .keys()
                    .filter(|key| !non_enumerable.contains(*key))
                    .cloned()
                    .collect::<Vec<_>>();
                keys.sort();
                for key in keys {
                    append_key(key, seen, output, limit)?;
                }
            }

            Value::Function(function) => {
                let hidden = function.non_enumerable.borrow();
                let mut keys = function
                    .properties
                    .borrow()
                    .keys()
                    .filter(|key| !hidden.contains(*key))
                    .cloned()
                    .collect::<Vec<_>>();
                keys.sort();
                for key in keys {
                    append_key(key, seen, output, limit)?;
                }
            }

            Value::NativeFunction(function) => {
                let hidden = function.non_enumerable.borrow();
                let mut keys = function
                    .properties
                    .borrow()
                    .keys()
                    .filter(|key| !hidden.contains(*key))
                    .cloned()
                    .collect::<Vec<_>>();
                keys.sort();
                for key in keys {
                    append_key(key, seen, output, limit)?;
                }
            }

            Value::String(string) => {
                let length = string.chars().count();
                if length > limit.saturating_sub(output.len()) {
                    return Err(JsError::LimitExceeded("for-in properties"));
                }

                for index in 0..length {
                    append_key(index.to_string(), seen, output, limit)?;
                }
            }

            // Nullish values and non-enumerable primitive/function/host
            // properties produce no enumerable own keys in this runtime.
            Value::Undefined
            | Value::Null
            | Value::Boolean(_)
            | Value::Number(_)
            | Value::ModuleNamespace(_) => {}

            Value::HostObject(host) => {
                let mut keys = host.own_property_keys(false)?.unwrap_or_default();
                keys.sort();
                for key in keys {
                    append_key(key, seen, output, limit)?;
                }
            }
        }

        Ok(())
    }

    let mut seen = HashSet::new();
    let mut output = Vec::new();
    collect(value, &mut seen, &mut output, property_limit, 0)?;
    Ok(output)
}

fn add_values(left: Value, right: Value) -> Value {
    if matches!(left, Value::String(_)) || matches!(right, Value::String(_)) {
        Value::String(format!("{}{}", left.to_js_string(), right.to_js_string()))
    } else {
        Value::Number(left.to_number() + right.to_number())
    }
}

fn js_to_int32(value: &Value) -> i32 {
    let number = value.to_number();
    if !number.is_finite() || number == 0.0 {
        return 0;
    }
    number.trunc().rem_euclid(4_294_967_296.0) as u32 as i32
}

fn object_from_constructor_arguments(
    arguments: &[Value],
    object_prototype: &Value,
) -> Result<Value, JsError> {
    if let Some(value) = arguments.first() {
        if is_object_like(value) {
            return Ok(value.clone());
        }
    }

    Ok(Value::Object(Rc::new(RefCell::new(ObjectValue {
        properties: HashMap::new(),
        accessors: HashMap::new(),
        prototype: Some(object_prototype.clone()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: HashSet::new(),
    }))))
}

fn freeze_object_value(value: &Value) -> Result<(), JsError> {
    match value {
        Value::Object(object) => object.borrow().frozen.set(true),
        Value::Array(array) => array.frozen.set(true),
        Value::Function(function) => function.frozen.set(true),
        Value::NativeFunction(function) => function.frozen.set(true),
        Value::HostObject(_) | Value::ModuleNamespace(_) => {
            return Err(JsError::Unsupported(
                "Freezing this host or namespace object is not supported".into(),
            ));
        }
        Value::Undefined
        | Value::Null
        | Value::Boolean(_)
        | Value::Number(_)
        | Value::String(_) => {}
    }
    Ok(())
}

fn object_is_frozen(value: &Value) -> Result<bool, JsError> {
    match value {
        Value::Object(object) => Ok(object.borrow().frozen.get()),
        Value::Array(array) => Ok(array.frozen.get()),
        Value::Function(function) => Ok(function.frozen.get()),
        Value::NativeFunction(function) => Ok(function.frozen.get()),
        Value::HostObject(_) | Value::ModuleNamespace(_) => Ok(false),
        Value::Undefined
        | Value::Null
        | Value::Boolean(_)
        | Value::Number(_)
        | Value::String(_) => Ok(true),
    }
}

fn object_is_extensible(value: &Value) -> bool {
    match value {
        Value::Object(object) => !object.borrow().frozen.get(),
        Value::Array(array) => !array.frozen.get(),
        Value::Function(function) => !function.frozen.get(),
        Value::NativeFunction(function) => !function.frozen.get(),
        Value::HostObject(_) => true,
        Value::ModuleNamespace(_) => false,
        Value::Undefined
        | Value::Null
        | Value::Boolean(_)
        | Value::Number(_)
        | Value::String(_) => false,
    }
}

fn object_set_prototype_of(arguments: &[Value]) -> Result<Value, JsError> {
    let target = arguments.first().cloned().unwrap_or(Value::Undefined);
    if !is_object_like(&target) {
        return Err(JsError::Type(
            "Object.setPrototypeOf target must be an object".into(),
        ));
    }

    let prototype = arguments.get(1).cloned().unwrap_or(Value::Undefined);
    let prototype = match prototype {
        Value::Null => None,
        value if is_object_like(&value) => Some(value),
        _ => {
            return Err(JsError::Type(
                "Object.setPrototypeOf prototype must be an object or null".into(),
            ));
        }
    };

    let existing_prototype = object_prototype(&target);
    let frozen = match &target {
        Value::Object(object) => object.borrow().frozen.get(),
        Value::Array(array) => array.frozen.get(),
        Value::Function(function) => function.frozen.get(),
        Value::NativeFunction(function) => function.frozen.get(),
        Value::HostObject(_) => false,
        Value::ModuleNamespace(_) => true,
        _ => true,
    };

    // Setting an unchanged prototype is valid even for frozen objects.
    if existing_prototype == prototype {
        return Ok(target);
    }

    if frozen {
        return Err(JsError::Type(
            "Cannot change the prototype of a frozen or non-extensible object".into(),
        ));
    }

    // Reject cycles and bound prototype-chain traversal.
    let mut current = prototype.clone();
    for _ in 0..MAX_PROTOTYPE_CHAIN_DEPTH {
        let Some(candidate) = current else {
            break;
        };

        if candidate == target {
            return Err(JsError::Type(
                "Object.setPrototypeOf would create a prototype cycle".into(),
            ));
        }

        current = object_prototype(&candidate);
    }

    if current.is_some() {
        return Err(JsError::LimitExceeded("prototype chain depth"));
    }

    let changed = match &target {
        Value::Object(object) => {
            object.borrow_mut().prototype = prototype.clone();
            true
        }
        Value::Array(array) => {
            *array.prototype.borrow_mut() = prototype.clone();
            true
        }
        Value::Function(function) => {
            *function.object_prototype.borrow_mut() = prototype.clone();
            true
        }
        Value::NativeFunction(function) => {
            *function.object_prototype.borrow_mut() = prototype.clone();
            true
        }
        Value::HostObject(host) => host.set_prototype(prototype)?,
        Value::ModuleNamespace(_) => false,
        _ => false,
    };

    if !changed {
        return Err(JsError::Type(
            "This host object does not support changing its prototype".into(),
        ));
    }

    Ok(target)
}

fn object_get_prototype_of(arguments: &[Value]) -> Result<Value, JsError> {
    let target = arguments.first().cloned().unwrap_or(Value::Undefined);

    if matches!(target, Value::Null | Value::Undefined) {
        return Err(JsError::Type(
            "Object.getPrototypeOf cannot convert null or undefined to object".into(),
        ));
    }

    if !is_object_like(&target) {
        return Err(JsError::Type(
            "Object.getPrototypeOf requires an object in this runtime".into(),
        ));
    }

    Ok(object_prototype(&target).unwrap_or(Value::Null))
}

fn object_create(arguments: &[Value]) -> Result<Value, JsError> {
    let prototype = arguments.first().cloned().unwrap_or(Value::Undefined);
    let prototype = match prototype {
        Value::Null => None,
        value if is_object_like(&value) => Some(value),
        value => {
            if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                let rejected_type = match &value {
                    Value::Undefined => "undefined",
                    Value::Null => "null",
                    Value::Boolean(_) => "boolean",
                    Value::Number(_) => "number",
                    Value::String(_) => "string",
                    Value::Array(_) => "array",
                    Value::Object(_) => "object",
                    Value::Function(_) => "function",
                    Value::NativeFunction(_) => "native-function",
                    Value::HostObject(_) => "host-object",
                    Value::ModuleNamespace(_) => "module-namespace",
                };
                eprintln!("Katz JS Object.create rejected prototype type: {rejected_type}");
            }
            return Err(JsError::Type(
                "Object.create prototype must be an object or null".into(),
            ));
        }
    };

    if arguments
        .get(1)
        .is_some_and(|value| !matches!(value, Value::Undefined))
    {
        return Err(JsError::Unsupported(
            "Object.create property descriptors are not implemented".into(),
        ));
    }

    Ok(Value::Object(Rc::new(RefCell::new(ObjectValue {
        properties: HashMap::new(),
        accessors: HashMap::new(),
        prototype,
        frozen: std::cell::Cell::new(false),
        non_enumerable: HashSet::new(),
    }))))
}

fn object_own_keys(value: &Value, include_non_enumerable: bool) -> Result<Vec<String>, JsError> {
    let mut keys = match value {
        Value::Object(object) => {
            let object = object.borrow();
            let mut keys = object
                .properties
                .keys()
                .filter(|key| include_non_enumerable || !object.non_enumerable.contains(*key))
                .cloned()
                .collect::<Vec<_>>();
            keys.extend(
                object
                    .accessors
                    .iter()
                    .filter(|(_, descriptor)| include_non_enumerable || descriptor.enumerable)
                    .map(|(key, _)| key.clone()),
            );
            keys
        }
        Value::Array(array) => {
            let length = array.elements.borrow().len();
            let holes = array.holes.borrow();
            let mut keys = (0..length)
                .filter(|index| !holes.contains(index))
                .map(|index| index.to_string())
                .collect::<Vec<_>>();
            let non_enumerable = array.non_enumerable.borrow();
            keys.extend(
                array
                    .properties
                    .borrow()
                    .keys()
                    .filter(|key| include_non_enumerable || !non_enumerable.contains(*key))
                    .cloned(),
            );
            if include_non_enumerable {
                keys.push("length".to_owned());
            }
            keys
        }
        Value::Function(function) => {
            let hidden = function.non_enumerable.borrow();
            let mut keys = function
                .properties
                .borrow()
                .keys()
                .filter(|key| include_non_enumerable || !hidden.contains(*key))
                .cloned()
                .collect::<Vec<_>>();
            if include_non_enumerable {
                keys.extend([
                    "length".to_owned(),
                    "name".to_owned(),
                    "prototype".to_owned(),
                ]);
            }
            keys
        }
        Value::NativeFunction(function) => {
            let hidden = function.non_enumerable.borrow();
            let mut keys = function
                .properties
                .borrow()
                .keys()
                .filter(|key| include_non_enumerable || !hidden.contains(*key))
                .filter(|key| {
                    include_non_enumerable
                        || !(function.name == "Object" && key.as_str() == "prototype")
                })
                .cloned()
                .collect::<Vec<_>>();
            if include_non_enumerable {
                keys.extend(["length".to_owned(), "name".to_owned()]);
                if matches!(
                    &function.kind,
                    NativeFunctionKind::ArrayConstructor(_)
                        | NativeFunctionKind::Uint8ArrayConstructor(_)
                ) {
                    keys.push("prototype".to_owned());
                }
                if matches!(&function.kind, NativeFunctionKind::Uint8ArrayConstructor(_)) {
                    keys.push("BYTES_PER_ELEMENT".to_owned());
                }
            }
            keys
        }
        Value::HostObject(host) => host
            .own_property_keys(include_non_enumerable)?
            .unwrap_or_default(),
        Value::String(string) => {
            let mut keys = (0..string.chars().count())
                .map(|index| index.to_string())
                .collect::<Vec<_>>();
            if include_non_enumerable {
                keys.push("length".to_owned());
            }
            keys
        }
        Value::Null | Value::Undefined => {
            return Err(JsError::Type(
                "Cannot convert null or undefined to object".into(),
            ));
        }
        _ => Vec::new(),
    };

    keys.sort();
    keys.dedup();
    Ok(keys)
}

fn object_keys(arguments: &[Value]) -> Result<Value, JsError> {
    let value = arguments
        .first()
        .ok_or_else(|| JsError::Type("Object.keys requires an argument".into()))?;
    Value::array(
        object_own_keys(value, false)?
            .into_iter()
            .map(Value::String)
            .collect(),
    )
}

fn object_get_own_property_names(arguments: &[Value]) -> Result<Value, JsError> {
    let value = arguments
        .first()
        .ok_or_else(|| JsError::Type("Object.getOwnPropertyNames requires an argument".into()))?;
    Value::array(
        object_own_keys(value, true)?
            .into_iter()
            .map(Value::String)
            .collect(),
    )
}

fn object_own_value(value: &Value, property: &str) -> Result<Option<Value>, JsError> {
    let result = match value {
        Value::Object(object) => object.borrow().properties.get(property).cloned(),
        Value::Array(array) => {
            if property == "length" {
                Some(Value::Number(array.elements.borrow().len() as f64))
            } else if let Some(index) = array_index(property) {
                if array.holes.borrow().contains(&index) {
                    None
                } else {
                    array.elements.borrow().get(index).cloned()
                }
            } else {
                array.properties.borrow().get(property).cloned()
            }
        }
        Value::Function(function) => {
            function
                .properties
                .borrow()
                .get(property)
                .cloned()
                .or_else(|| match property {
                    "name" => Some(Value::String(function.name.clone())),
                    "length" => Some(Value::Number(function.parameters.len() as f64)),
                    "prototype" => Some(function.prototype.borrow().clone()),
                    _ => None,
                })
        }
        Value::NativeFunction(function) => function
            .properties
            .borrow()
            .get(property)
            .cloned()
            .or_else(|| match property {
                "name" => Some(Value::String(function.name.clone())),
                "length" => Some(Value::Number(native_function_length(function) as f64)),
                "prototype" => match &function.kind {
                    NativeFunctionKind::ArrayConstructor(prototype)
                    | NativeFunctionKind::Uint8ArrayConstructor(prototype) => {
                        Some(prototype.borrow().clone())
                    }
                    _ => None,
                },
                "BYTES_PER_ELEMENT"
                    if matches!(&function.kind, NativeFunctionKind::Uint8ArrayConstructor(_)) =>
                {
                    Some(Value::Number(1.0))
                }
                _ => None,
            }),
        Value::String(string) => {
            if property == "length" {
                Some(Value::Number(string.chars().count() as f64))
            } else {
                array_index(property)
                    .and_then(|index| string.chars().nth(index))
                    .map(|character| Value::String(character.to_string()))
            }
        }
        Value::HostObject(host) => {
            if host.has_property(property)? {
                Some(host.get(property)?)
            } else {
                None
            }
        }
        _ => None,
    };
    Ok(result)
}

fn object_has_own_property(value: &Value, property: &str) -> Result<bool, JsError> {
    match value {
        Value::Object(object) => {
            let object = object.borrow();
            Ok(object.properties.contains_key(property) || object.accessors.contains_key(property))
        }
        Value::Array(array) => {
            if property == "length" {
                return Ok(true);
            }

            if let Some(index) = array_index(property) {
                return Ok(
                    index < array.elements.borrow().len() && !array.holes.borrow().contains(&index)
                );
            }

            Ok(array.properties.borrow().contains_key(property))
        }
        Value::Function(function) => Ok(function.properties.borrow().contains_key(property)
            || matches!(property, "name" | "length" | "prototype")),
        Value::NativeFunction(function) => Ok(function.properties.borrow().contains_key(property)
            || matches!(property, "name" | "length")
            || (property == "prototype"
                && matches!(
                    &function.kind,
                    NativeFunctionKind::ArrayConstructor(_)
                        | NativeFunctionKind::Uint8ArrayConstructor(_)
                ))
            || (property == "BYTES_PER_ELEMENT"
                && matches!(&function.kind, NativeFunctionKind::Uint8ArrayConstructor(_)))),
        Value::HostObject(host) => host.has_property(property),
        Value::String(string) => Ok(matches!(
            property,
            "length"
                | "toString"
                | "valueOf"
                | "split"
                | "indexOf"
                | "lastIndexOf"
                | "toLowerCase"
                | "toUpperCase"
        ) || array_index(property)
            .is_some_and(|index| string.chars().nth(index).is_some())),
        Value::Null | Value::Undefined => Err(JsError::Type(
            "Cannot convert null or undefined to object".into(),
        )),
        _ => Ok(false),
    }
}

fn object_own_property_is_enumerable(value: &Value, property: &str) -> Result<bool, JsError> {
    match value {
        Value::Object(object) => {
            let object = object.borrow();
            if let Some(accessor) = object.accessors.get(property) {
                return Ok(accessor.enumerable);
            }
            Ok(object.properties.contains_key(property)
                && !object.non_enumerable.contains(property))
        }
        Value::Array(array) => {
            if property == "length" {
                return Ok(false);
            }
            if let Some(index) = array_index(property) {
                return Ok(index < array.elements.borrow().len()
                    && !array.holes.borrow().contains(&index)
                    && !array.non_enumerable.borrow().contains(property));
            }
            Ok(array.properties.borrow().contains_key(property)
                && !array.non_enumerable.borrow().contains(property))
        }
        Value::Function(function) => Ok(function.properties.borrow().contains_key(property)
            && !function.non_enumerable.borrow().contains(property)
            && !matches!(property, "name" | "length" | "prototype")),
        Value::NativeFunction(function) => Ok(function.properties.borrow().contains_key(property)
            && !function.non_enumerable.borrow().contains(property)
            && !matches!(property, "name" | "length" | "prototype")),
        Value::HostObject(host) => {
            if let Some(accessor) = host.accessor_descriptor(property)? {
                return Ok(accessor.enumerable);
            }
            Ok(host
                .own_property_keys(false)?
                .is_some_and(|keys| keys.iter().any(|key| key == property)))
        }
        Value::String(string) => {
            Ok(array_index(property).is_some_and(|index| string.chars().nth(index).is_some()))
        }
        Value::Null | Value::Undefined => Err(JsError::Type(
            "Cannot convert null or undefined to object".into(),
        )),
        _ => Ok(false),
    }
}

fn object_accessor_descriptor_value(descriptor: &HostAccessorDescriptor, frozen: bool) -> Value {
    Value::Object(Rc::new(RefCell::new(ObjectValue {
        properties: HashMap::from([
            (
                "get".to_owned(),
                descriptor.getter.clone().unwrap_or(Value::Undefined),
            ),
            (
                "set".to_owned(),
                descriptor.setter.clone().unwrap_or(Value::Undefined),
            ),
            (
                "enumerable".to_owned(),
                Value::Boolean(descriptor.enumerable),
            ),
            (
                "configurable".to_owned(),
                Value::Boolean(descriptor.configurable && !frozen),
            ),
        ]),
        accessors: HashMap::new(),
        prototype: None,
        frozen: std::cell::Cell::new(false),
        non_enumerable: HashSet::new(),
    })))
}

fn object_descriptor(value: Value, enumerable: bool, frozen: bool) -> Value {
    Value::Object(Rc::new(RefCell::new(ObjectValue {
        properties: HashMap::from([
            ("value".to_owned(), value),
            ("writable".to_owned(), Value::Boolean(!frozen)),
            ("enumerable".to_owned(), Value::Boolean(enumerable)),
            ("configurable".to_owned(), Value::Boolean(!frozen)),
        ]),
        accessors: HashMap::new(),
        prototype: None,
        frozen: std::cell::Cell::new(false),
        non_enumerable: HashSet::new(),
    })))
}

fn append_replacement_bounded(output: &mut String, value: &str) -> Result<(), JsError> {
    if output.len().saturating_add(value.len()) > MAX_SOURCE_SIZE {
        return Err(JsError::LimitExceeded("string replacement output"));
    }
    output.push_str(value);
    Ok(())
}

fn append_replacement_template(
    output: &mut String,
    template: &str,
    input: &str,
    start: usize,
    end: usize,
    captures: &[Option<String>],
) -> Result<(), JsError> {
    let mut chars = template.chars().peekable();

    while let Some(character) = chars.next() {
        if character != '$' {
            let value = character.to_string();
            append_replacement_bounded(output, &value)?;
            continue;
        }

        match chars.peek().copied() {
            Some('$') => {
                chars.next();
                append_replacement_bounded(output, "$")?;
            }
            Some('&') => {
                chars.next();
                if let Some(Some(matched)) = captures.first() {
                    append_replacement_bounded(output, matched)?;
                }
            }
            Some('`') => {
                chars.next();
                append_replacement_bounded(output, &input[..start])?;
            }
            Some('\'') => {
                chars.next();
                append_replacement_bounded(output, &input[end..])?;
            }
            Some(first @ '0'..='9') => {
                chars.next();
                let first_index = first.to_digit(10).unwrap_or(0) as usize;
                let mut group_index = None;

                if let Some(second) = chars.peek().copied().filter(char::is_ascii_digit) {
                    let candidate = first_index * 10 + second.to_digit(10).unwrap_or(0) as usize;
                    if candidate > 0 && candidate < captures.len() {
                        chars.next();
                        group_index = Some(candidate);
                    }
                }

                if group_index.is_none() && first_index > 0 && first_index < captures.len() {
                    group_index = Some(first_index);
                }

                if let Some(index) = group_index {
                    if let Some(Some(capture)) = captures.get(index) {
                        append_replacement_bounded(output, capture)?;
                    }
                } else {
                    append_replacement_bounded(output, "$")?;
                    let digit = first.to_string();
                    append_replacement_bounded(output, &digit)?;
                }
            }
            _ => append_replacement_bounded(output, "$")?,
        }
    }

    Ok(())
}

fn string_replacement_text(
    replacement: &Value,
    input: &str,
    start: usize,
    end: usize,
    captures: &[Option<String>],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<String, JsError> {
    if matches!(replacement, Value::Function(_) | Value::NativeFunction(_)) {
        let mut arguments = captures
            .iter()
            .map(|capture| {
                capture
                    .as_ref()
                    .map(|capture| Value::String(capture.clone()))
                    .unwrap_or(Value::Undefined)
            })
            .collect::<Vec<_>>();

        // JavaScript replacement callback offsets use UTF-16 code units.
        let offset = input[..start].encode_utf16().count();
        arguments.push(Value::Number(offset as f64));
        arguments.push(Value::String(input.to_owned()));

        return Ok(runtime
            .call_with_this(replacement.clone(), Value::Undefined, arguments, budget)?
            .to_js_string());
    }

    let mut output = String::new();
    append_replacement_template(
        &mut output,
        &replacement.to_js_string(),
        input,
        start,
        end,
        captures,
    )?;
    Ok(output)
}

fn string_match(
    input: &str,
    arguments: &[Value],
    array_prototype: Value,
) -> Result<Value, JsError> {
    let (regex, global, last_index) = match arguments.first() {
        Some(Value::HostObject(host)) => {
            if let Some(regexp) = host.as_any().downcast_ref::<RegexHostObject>() {
                (
                    regexp.regex.clone(),
                    regexp.global,
                    Some(regexp.last_index.clone()),
                )
            } else {
                let pattern = arguments[0].to_js_string();
                let Value::HostObject(host) =
                    make_regexp_value(&pattern, "", array_prototype.clone())?
                else {
                    unreachable!("RegExp factory returns a host object")
                };
                let regexp = host
                    .as_any()
                    .downcast_ref::<RegexHostObject>()
                    .expect("RegExp factory returns RegexHostObject");
                (regexp.regex.clone(), false, None)
            }
        }
        None | Some(Value::Undefined) => {
            let Value::HostObject(host) = make_regexp_value("", "", array_prototype.clone())?
            else {
                unreachable!("RegExp factory returns a host object")
            };
            let regexp = host
                .as_any()
                .downcast_ref::<RegexHostObject>()
                .expect("RegExp factory returns RegexHostObject");
            (regexp.regex.clone(), false, None)
        }
        Some(pattern) => {
            let pattern = pattern.to_js_string();
            let Value::HostObject(host) = make_regexp_value(&pattern, "", array_prototype.clone())?
            else {
                unreachable!("RegExp factory returns a host object")
            };
            let regexp = host
                .as_any()
                .downcast_ref::<RegexHostObject>()
                .expect("RegExp factory returns RegexHostObject");
            (regexp.regex.clone(), false, None)
        }
    };

    if global {
        if let Some(last_index) = &last_index {
            *last_index.borrow_mut() = Value::Number(0.0);
        }

        let mut matches = Vec::new();

        for captures in regex.captures_iter(input) {
            let captures = captures.map_err(regexp_execution_error)?;
            let Some(matched) = captures.get(0) else {
                continue;
            };

            if matches.len() >= MAX_ARRAY_LENGTH {
                return Err(JsError::LimitExceeded("array length"));
            }

            matches.push(Value::String(matched.as_str().to_owned()));
        }

        // Global String.match resets lastIndex before matching and leaves it
        // at zero after the final failed search.
        if let Some(last_index) = &last_index {
            *last_index.borrow_mut() = Value::Number(0.0);
        }

        if matches.is_empty() {
            return Ok(Value::Null);
        }

        return Ok(Value::Array(Rc::new(ArrayValue {
            elements: RefCell::new(matches),
            properties: RefCell::new(HashMap::new()),
            holes: RefCell::new(HashSet::new()),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            prototype: RefCell::new(Some(array_prototype.clone())),
        })));
    }

    let Some(captures) = regex.captures(input).map_err(regexp_execution_error)? else {
        return Ok(Value::Null);
    };

    let match_start = captures.get(0).map(|matched| matched.start()).unwrap_or(0);

    let mut elements = Vec::with_capacity(regex.captures_len());

    for index in 0..regex.captures_len() {
        elements.push(
            captures
                .get(index)
                .map(|matched| Value::String(matched.as_str().to_owned()))
                .unwrap_or(Value::Undefined),
        );
    }

    let mut properties = HashMap::new();
    properties.insert("index".to_owned(), Value::Number(match_start as f64));
    properties.insert("input".to_owned(), Value::String(input.to_owned()));

    Ok(Value::Array(Rc::new(ArrayValue {
        elements: RefCell::new(elements),
        properties: RefCell::new(properties),
        holes: RefCell::new(HashSet::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        prototype: RefCell::new(Some(array_prototype.clone())),
    })))
}

fn string_replace(
    input_value: &str,
    arguments: &[Value],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    let input = input_value.to_owned();
    let replacement = arguments.get(1).cloned().unwrap_or(Value::Undefined);

    let regexp = arguments.first().and_then(|pattern| match pattern {
        Value::HostObject(host) => host
            .as_any()
            .downcast_ref::<RegexHostObject>()
            .map(|regexp| {
                (
                    regexp.regex.clone(),
                    regexp.global,
                    regexp.last_index.clone(),
                )
            }),
        _ => None,
    });

    let mut output = String::new();
    let mut copied_until = 0usize;

    if let Some((regex, global, last_index)) = regexp {
        // String.replace starts global regular expressions from the beginning.
        if global {
            *last_index.borrow_mut() = Value::Number(0.0);
        }

        let mut replaced = false;

        for captures in regex.captures_iter(&input) {
            let captures = captures.map_err(regexp_execution_error)?;
            if replaced && !global {
                break;
            }

            let Some(matched) = captures.get(0) else {
                continue;
            };

            let start = matched.start();
            let end = matched.end();

            append_replacement_bounded(&mut output, &input[copied_until..start])?;

            let capture_values = (0..regex.captures_len())
                .map(|index| {
                    captures
                        .get(index)
                        .map(|capture| capture.as_str().to_owned())
                })
                .collect::<Vec<_>>();

            let replacement_text = string_replacement_text(
                &replacement,
                &input,
                start,
                end,
                &capture_values,
                runtime,
                budget,
            )?;

            append_replacement_bounded(&mut output, &replacement_text)?;
            copied_until = end;
            replaced = true;
        }

        if output.is_empty() && !replaced {
            return Ok(Value::String(input));
        }

        return_value_with_suffix(&mut output, &input, copied_until)?;
        Ok(Value::String(output))
    } else {
        let search = arguments
            .first()
            .map(Value::to_js_string)
            .unwrap_or_else(|| "undefined".to_owned());

        if let Some(start) = input.find(&search) {
            let end = start + search.len();

            append_replacement_bounded(&mut output, &input[..start])?;

            let replacement_text = string_replacement_text(
                &replacement,
                &input,
                start,
                end,
                &[Some(search)],
                runtime,
                budget,
            )?;

            append_replacement_bounded(&mut output, &replacement_text)?;
            copied_until = end;
        }

        if copied_until == 0 && output.is_empty() {
            return Ok(Value::String(input));
        }

        return_value_with_suffix(&mut output, &input, copied_until)?;
        Ok(Value::String(output))
    }
}

fn return_value_with_suffix(
    output: &mut String,
    input: &str,
    copied_until: usize,
) -> Result<(), JsError> {
    append_replacement_bounded(output, &input[copied_until..])
}

fn json_append_bounded(output: &mut String, value: &str) -> Result<(), JsError> {
    let next_length = output.len().saturating_add(value.len());
    if next_length > MAX_SOURCE_SIZE {
        return Err(JsError::LimitExceeded("JSON output size"));
    }
    output.push_str(value);
    Ok(())
}

fn json_append_indent(output: &mut String, gap: &str, depth: usize) -> Result<(), JsError> {
    for _ in 0..depth {
        json_append_bounded(output, gap)?;
    }
    Ok(())
}

fn json_quote_string(value: &str) -> Result<String, JsError> {
    serde_json::to_string(value)
        .map_err(|error| JsError::Type(format!("JSON string encoding failed: {error}")))
}

fn native_function_length(function: &NativeFunctionValue) -> usize {
    match &function.kind {
        NativeFunctionKind::ArrayPush(_)
        | NativeFunctionKind::ArraySome(_)
        | NativeFunctionKind::ArrayFind(_)
        | NativeFunctionKind::ArrayPrototypeIndexOf
        | NativeFunctionKind::ArrayPrototypeIncludes
        | NativeFunctionKind::ArrayPrototypeConcat
        | NativeFunctionKind::ArrayPrototypeForEach
        | NativeFunctionKind::ArrayPrototypeMap
        | NativeFunctionKind::ArrayPrototypeFilter
        | NativeFunctionKind::ArrayPrototypeSort
        | NativeFunctionKind::ArrayPrototypeJoin
        | NativeFunctionKind::Uint8ArrayPrototypeSlice
        | NativeFunctionKind::Uint32ArrayPrototypeSlice
        | NativeFunctionKind::Float32ArrayPrototypeSlice
        | NativeFunctionKind::Float64ArrayPrototypeSlice
        | NativeFunctionKind::ArrayBufferPrototypeSlice
        | NativeFunctionKind::SetPrototypeAdd
        | NativeFunctionKind::SetPrototypeHas
        | NativeFunctionKind::SetPrototypeDelete
        | NativeFunctionKind::SetPrototypeForEach
        | NativeFunctionKind::MapPrototypeGet
        | NativeFunctionKind::MapPrototypeHas
        | NativeFunctionKind::MapPrototypeDelete
        | NativeFunctionKind::MapPrototypeForEach
        | NativeFunctionKind::WeakMapPrototypeGet
        | NativeFunctionKind::WeakMapPrototypeHas
        | NativeFunctionKind::WeakMapPrototypeDelete
        | NativeFunctionKind::StringCharAt(_)
        | NativeFunctionKind::StringCharCodeAt(_)
        | NativeFunctionKind::StringIndexOf(_)
        | NativeFunctionKind::StringLastIndexOf(_)
        | NativeFunctionKind::StringMatch(_)
        | NativeFunctionKind::StringPrototypeMatch
        | NativeFunctionKind::FunctionPrototypeCall
        | NativeFunctionKind::FunctionPrototypeBind
        | NativeFunctionKind::RegExpConstructor
        | NativeFunctionKind::RegExpPrototypeTest
        | NativeFunctionKind::RegExpPrototypeExec
        | NativeFunctionKind::ObjectPrototypeHasOwnProperty
        | NativeFunctionKind::ObjectPrototypeIsPrototypeOf
        | NativeFunctionKind::ObjectPrototypePropertyIsEnumerable => {
            if matches!(&function.kind, NativeFunctionKind::RegExpConstructor) {
                2
            } else {
                1
            }
        }
        NativeFunctionKind::DataViewGet(kind) => match kind {
            DataViewElementKind::Int8 | DataViewElementKind::Uint8 => 1,
            _ => 2,
        },
        NativeFunctionKind::DataViewSet(kind) => match kind {
            DataViewElementKind::Int8 | DataViewElementKind::Uint8 => 2,
            _ => 3,
        },
        NativeFunctionKind::TypedArraySet => 1,
        NativeFunctionKind::TypedArraySubarray => 2,
        NativeFunctionKind::ArrayPop(_)
        | NativeFunctionKind::ArrayPrototypeShift
        | NativeFunctionKind::StringToLowerCase(_)
        | NativeFunctionKind::StringToUpperCase(_)
        | NativeFunctionKind::FunctionPrototypeToString
        | NativeFunctionKind::StringPrototypeToString
        | NativeFunctionKind::NumberPrototypeValueOf
        | NativeFunctionKind::SetPrototypeClear
        | NativeFunctionKind::MapPrototypeClear
        | NativeFunctionKind::MapConstructor(_)
        | NativeFunctionKind::WeakMapConstructor(_)
        | NativeFunctionKind::SetConstructor(_) => 0,
        NativeFunctionKind::ArrayConstructor(_)
        | NativeFunctionKind::Uint8ArrayConstructor(_)
        | NativeFunctionKind::ObjectConstructor
        | NativeFunctionKind::PromiseConstructor
        | NativeFunctionKind::NumberConstructor
        | NativeFunctionKind::NumberPrototypeToString => 1,
        NativeFunctionKind::ObjectFreeze
        | NativeFunctionKind::ObjectIsFrozen
        | NativeFunctionKind::ObjectIsExtensible => 1,
        NativeFunctionKind::ObjectSetPrototypeOf => 2,
        NativeFunctionKind::ObjectDefineProperty => 3,
        NativeFunctionKind::ObjectDefineProperties => 2,
        NativeFunctionKind::ObjectGetOwnPropertyDescriptor => 2,
        NativeFunctionKind::FunctionCall(_) => 1,
        NativeFunctionKind::FunctionApply(_) => 2,
        NativeFunctionKind::FunctionBind(_) => 1,
        NativeFunctionKind::BoundFunction {
            target,
            bound_arguments,
            ..
        } => callable_length(target).saturating_sub(bound_arguments.len()),
        NativeFunctionKind::MapPrototypeSet
        | NativeFunctionKind::WeakMapPrototypeSet
        | NativeFunctionKind::FunctionPrototypeApply => 2,
        NativeFunctionKind::ArrayPrototypeSlice
        | NativeFunctionKind::ArrayPrototypeSplice
        | NativeFunctionKind::StringSlice(_)
        | NativeFunctionKind::StringPrototypeSlice
        | NativeFunctionKind::StringSubstring(_)
        | NativeFunctionKind::StringPrototypeSubstring
        | NativeFunctionKind::StringSplit(_)
        | NativeFunctionKind::StringReplace(_) => 2,
        NativeFunctionKind::HostConstructor(_) if function.name == "Date" => 7,
        NativeFunctionKind::HostConstructor(_) => 1,
        NativeFunctionKind::Host(_) | NativeFunctionKind::HostWithContext(_) => {
            match function.name.as_str() {
                "parse" => 2,
                "stringify" => 3,
                "create" => 2,
                "getPrototypeOf" => 1,
                "keys" => 1,
                "getOwnPropertyNames" => 1,
                "getOwnPropertyDescriptor" => 2,
                "defineProperty" => 3,
                "now" => 0,
                "resolve" | "reject" | "catch" | "finally" => 1,
                "then" => 2,
                _ => 0,
            }
        }
    }
}

fn make_function_prototype_to_string() -> Value {
    Value::NativeFunction(Rc::new(NativeFunctionValue {
        name: "toString".to_owned(),
        properties: RefCell::new(HashMap::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        kind: NativeFunctionKind::FunctionPrototypeToString,
        object_prototype: RefCell::new(None),
    }))
}

fn make_string_prototype_to_string() -> Value {
    Value::NativeFunction(Rc::new(NativeFunctionValue {
        name: "toString".to_owned(),
        properties: RefCell::new(HashMap::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        kind: NativeFunctionKind::StringPrototypeToString,
        object_prototype: RefCell::new(None),
    }))
}

fn make_function_method(target: Value, apply: bool) -> Value {
    Value::NativeFunction(Rc::new(NativeFunctionValue {
        name: if apply { "apply" } else { "call" }.to_owned(),
        properties: RefCell::new(HashMap::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        kind: if apply {
            NativeFunctionKind::FunctionApply(target)
        } else {
            NativeFunctionKind::FunctionCall(target)
        },
        object_prototype: RefCell::new(None),
    }))
}

fn make_function_bind_method(target: Value) -> Value {
    Value::NativeFunction(Rc::new(NativeFunctionValue {
        name: "bind".to_owned(),
        properties: RefCell::new(HashMap::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        kind: NativeFunctionKind::FunctionBind(target),
        object_prototype: RefCell::new(None),
    }))
}

fn callable_name(target: &Value) -> String {
    match target {
        Value::Function(function) => function.name.clone(),
        Value::NativeFunction(function) => function.name.clone(),
        _ => String::new(),
    }
}

fn callable_length(target: &Value) -> usize {
    match target {
        Value::Function(function) => function.parameters.len(),
        Value::NativeFunction(function) => native_function_length(function),
        _ => 0,
    }
}

fn create_bound_function(target: Value, arguments: Vec<Value>) -> Value {
    let requested_this = arguments.first().cloned().unwrap_or(Value::Undefined);
    let additional_arguments = arguments.into_iter().skip(1).collect::<Vec<_>>();

    // Rebinding a bound function retains the original receiver and appends
    // arguments after the ones already bound.
    let (target, bound_this, mut bound_arguments) = match &target {
        Value::NativeFunction(function) => match &function.kind {
            NativeFunctionKind::BoundFunction {
                target,
                bound_this,
                bound_arguments,
            } => (target.clone(), bound_this.clone(), bound_arguments.clone()),
            _ => (target.clone(), requested_this, Vec::new()),
        },
        _ => (target, requested_this, Vec::new()),
    };

    bound_arguments.extend(additional_arguments);
    let name = format!("bound {}", callable_name(&target));

    Value::NativeFunction(Rc::new(NativeFunctionValue {
        name,
        properties: RefCell::new(HashMap::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        kind: NativeFunctionKind::BoundFunction {
            target,
            bound_this,
            bound_arguments,
        },
        object_prototype: RefCell::new(None),
    }))
}

fn get_prototype_property(object: &Value, property: &str) -> Result<Value, JsError> {
    match object_prototype(object) {
        Some(prototype) => get_property(&prototype, property),
        None => Ok(Value::Undefined),
    }
}

fn get_property(object: &Value, property: &str) -> Result<Value, JsError> {
    if let Value::NativeFunction(function) = object {
        if let Some(value) = function.properties.borrow().get(property).cloned() {
            return Ok(value);
        }

        if property == "toString" && function.object_prototype.borrow().is_none() {
            return Ok(make_function_prototype_to_string());
        }
    }

    match object {
        Value::Object(object) => {
            let (own_value, prototype) = {
                let object = object.borrow();
                (
                    object.properties.get(property).cloned(),
                    object.prototype.clone(),
                )
            };

            if let Some(value) = own_value {
                Ok(value)
            } else if let Some(prototype) = prototype {
                get_property(&prototype, property)
            } else {
                Ok(Value::Undefined)
            }
        }

        Value::ModuleNamespace(namespace) => namespace.get(property),

        Value::Array(array) => {
            if property == "length" {
                return Ok(Value::Number(array.elements.borrow().len() as f64));
            }

            if let Some(value) = array.properties.borrow().get(property).cloned() {
                return Ok(value);
            }

            match property {
                "join" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "join".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeJoin,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "push" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "push".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPush(array.clone()),
                        object_prototype: RefCell::new(None),
                    })));
                }
                "pop" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "pop".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPop(array.clone()),
                        object_prototype: RefCell::new(None),
                    })));
                }
                "some" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "some".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArraySome(array.clone()),
                        object_prototype: RefCell::new(None),
                    })));
                }
                "find" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "find".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayFind(array.clone()),
                        object_prototype: RefCell::new(None),
                    })));
                }
                "shift" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "shift".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeShift,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "indexOf" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "indexOf".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeIndexOf,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "includes" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "includes".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeIncludes,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "splice" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "splice".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeSplice,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "slice" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "slice".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeSlice,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "concat" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "concat".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeConcat,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "forEach" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "forEach".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeForEach,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "map" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "map".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeMap,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "filter" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "filter".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeFilter,
                        object_prototype: RefCell::new(None),
                    })));
                }
                "sort" => {
                    return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                        name: "sort".into(),
                        properties: RefCell::new(HashMap::new()),
                        frozen: std::cell::Cell::new(false),
                        non_enumerable: RefCell::new(HashSet::new()),
                        kind: NativeFunctionKind::ArrayPrototypeSort,
                        object_prototype: RefCell::new(None),
                    })));
                }
                _ => {}
            }

            if let Some(index) = array_index(property) {
                let own_value = if array.holes.borrow().contains(&index) {
                    None
                } else {
                    array.elements.borrow().get(index).cloned()
                };

                if let Some(value) = own_value {
                    return Ok(value);
                }
            }

            get_prototype_property(object, property)
        }

        Value::HostObject(host) => {
            if host.has_property(property)? {
                host.get(property)
            } else if let Some(prototype) = host.prototype() {
                get_property(&prototype, property)
            } else {
                host.get(property)
            }
        }

        Value::String(value) => {
            if matches!(property, "toString" | "valueOf") {
                return Ok(make_string_prototype_to_string());
            }

            if property == "charAt" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "charAt".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringCharAt(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "charCodeAt" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "charCodeAt".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringCharCodeAt(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "substring" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "substring".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringSubstring(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "slice" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "slice".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringSlice(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "match" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "match".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringMatch(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "replace" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "replace".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringReplace(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "split" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "split".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringSplit(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "indexOf" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "indexOf".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringIndexOf(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "lastIndexOf" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "lastIndexOf".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringLastIndexOf(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "toLowerCase" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "toLowerCase".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringToLowerCase(value.clone()),
                    object_prototype: RefCell::new(None),
                })));
            }

            if property == "toUpperCase" {
                return Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                    name: "toUpperCase".into(),
                    properties: RefCell::new(HashMap::new()),
                    frozen: std::cell::Cell::new(false),
                    non_enumerable: RefCell::new(HashSet::new()),
                    kind: NativeFunctionKind::StringToUpperCase(value.clone()),
                    object_prototype: RefCell::new(None),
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

        Value::Null | Value::Undefined => {
            if std::env::var_os("KATZ_JS_DIAGNOSTICS").is_some() {
                eprintln!(
                    "Katz JS undefined property access: base={}, property={property}",
                    object.to_js_string()
                );
            }

            Err(JsError::Type(format!(
                "Cannot read properties of {}",
                object.to_js_string()
            )))
        }

        Value::Function(function) => {
            if let Some(value) = function.properties.borrow().get(property).cloned() {
                return Ok(value);
            }

            match property {
                "prototype" => Ok(function.prototype.borrow().clone()),
                "name" => Ok(Value::String(function.name.clone())),
                "length" => Ok(Value::Number(function.parameters.len() as f64)),
                "call" if function.object_prototype.borrow().is_none() => Ok(make_function_method(
                    Value::Function(function.clone()),
                    false,
                )),
                "apply" if function.object_prototype.borrow().is_none() => Ok(
                    make_function_method(Value::Function(function.clone()), true),
                ),
                "bind" if function.object_prototype.borrow().is_none() => {
                    Ok(make_function_bind_method(Value::Function(function.clone())))
                }
                "toString" if function.object_prototype.borrow().is_none() => {
                    Ok(make_function_prototype_to_string())
                }
                _ => get_prototype_property(object, property),
            }
        }

        Value::NativeFunction(function)
            if matches!(&function.kind, NativeFunctionKind::PromiseConstructor) =>
        {
            match property {
                "resolve" => Ok(Value::native_function("resolve", promise_resolve)),
                "reject" => Ok(Value::native_function("reject", promise_reject)),
                _ => get_prototype_property(object, property),
            }
        }

        Value::NativeFunction(function) if function.name == "Object" => match property {
            "create" => Ok(Value::native_function("create", object_create)),
            "getPrototypeOf" => Ok(Value::native_function(
                "getPrototypeOf",
                object_get_prototype_of,
            )),
            "keys" => Ok(Value::native_function("keys", object_keys)),
            "getOwnPropertyNames" => Ok(Value::native_function(
                "getOwnPropertyNames",
                object_get_own_property_names,
            )),
            "getOwnPropertyDescriptor" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "getOwnPropertyDescriptor".into(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ObjectGetOwnPropertyDescriptor,
                object_prototype: RefCell::new(None),
            }))),
            "defineProperty" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "defineProperty".into(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ObjectDefineProperty,
                object_prototype: RefCell::new(None),
            }))),
            "defineProperties" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "defineProperties".into(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::ObjectDefineProperties,
                object_prototype: RefCell::new(None),
            }))),
            "freeze" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "freeze".into(),
                properties: RefCell::new(HashMap::new()),
                non_enumerable: RefCell::new(HashSet::new()),
                frozen: std::cell::Cell::new(false),
                kind: NativeFunctionKind::ObjectFreeze,
                object_prototype: RefCell::new(None),
            }))),
            "isFrozen" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "isFrozen".into(),
                properties: RefCell::new(HashMap::new()),
                non_enumerable: RefCell::new(HashSet::new()),
                frozen: std::cell::Cell::new(false),
                kind: NativeFunctionKind::ObjectIsFrozen,
                object_prototype: RefCell::new(None),
            }))),
            "isExtensible" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "isExtensible".into(),
                properties: RefCell::new(HashMap::new()),
                non_enumerable: RefCell::new(HashSet::new()),
                frozen: std::cell::Cell::new(false),
                kind: NativeFunctionKind::ObjectIsExtensible,
                object_prototype: RefCell::new(None),
            }))),
            "setPrototypeOf" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "setPrototypeOf".into(),
                properties: RefCell::new(HashMap::new()),
                non_enumerable: RefCell::new(HashSet::new()),
                frozen: std::cell::Cell::new(false),
                kind: NativeFunctionKind::ObjectSetPrototypeOf,
                object_prototype: RefCell::new(None),
            }))),
            "call" | "apply" if function.object_prototype.borrow().is_none() => Ok(
                make_function_method(Value::NativeFunction(function.clone()), property == "apply"),
            ),
            "bind" => Ok(make_function_bind_method(Value::NativeFunction(
                function.clone(),
            ))),
            _ => get_prototype_property(object, property),
        },

        Value::NativeFunction(function)
            if matches!(property, "call" | "apply" | "bind")
                && function.object_prototype.borrow().is_none() =>
        {
            if property == "bind" {
                Ok(make_function_bind_method(Value::NativeFunction(
                    function.clone(),
                )))
            } else {
                Ok(make_function_method(
                    Value::NativeFunction(function.clone()),
                    property == "apply",
                ))
            }
        }

        Value::NativeFunction(function)
            if property == "prototype"
                && matches!(
                    &function.kind,
                    NativeFunctionKind::ArrayConstructor(_)
                        | NativeFunctionKind::Uint8ArrayConstructor(_)
                ) =>
        {
            match &function.kind {
                NativeFunctionKind::ArrayConstructor(prototype)
                | NativeFunctionKind::Uint8ArrayConstructor(prototype) => {
                    Ok(prototype.borrow().clone())
                }
                _ => unreachable!(),
            }
        }

        Value::NativeFunction(function)
            if property == "BYTES_PER_ELEMENT"
                && matches!(&function.kind, NativeFunctionKind::Uint8ArrayConstructor(_)) =>
        {
            Ok(Value::Number(1.0))
        }

        Value::NativeFunction(function) if function.name == "Date" && property == "now" => {
            Ok(Value::native_function("now", |_| {
                Ok(Value::Number(current_time_millis() as f64))
            }))
        }

        Value::NativeFunction(function) if property == "name" => {
            Ok(Value::String(function.name.clone()))
        }

        Value::NativeFunction(function) if property == "length" => {
            Ok(Value::Number(native_function_length(function) as f64))
        }

        Value::Number(_) => match property {
            "toString" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "toString".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::NumberPrototypeToString,
                object_prototype: RefCell::new(None),
            }))),
            "valueOf" => Ok(Value::NativeFunction(Rc::new(NativeFunctionValue {
                name: "valueOf".to_owned(),
                properties: RefCell::new(HashMap::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                kind: NativeFunctionKind::NumberPrototypeValueOf,
                object_prototype: RefCell::new(None),
            }))),
            _ => Ok(Value::Undefined),
        },

        Value::Boolean(_) => Ok(Value::Undefined),
        Value::NativeFunction(_) => get_prototype_property(object, property),
    }
}

fn is_object_like(value: &Value) -> bool {
    matches!(
        value,
        Value::Object(_)
            | Value::Array(_)
            | Value::Function(_)
            | Value::NativeFunction(_)
            | Value::HostObject(_)
            | Value::ModuleNamespace(_)
    )
}

fn object_prototype(value: &Value) -> Option<Value> {
    match value {
        Value::Object(object) => object.borrow().prototype.clone(),
        Value::Array(array) => array.prototype.borrow().clone(),
        Value::Function(function) => function.object_prototype.borrow().clone(),
        Value::NativeFunction(function) => function.object_prototype.borrow().clone(),
        Value::HostObject(host) => host.prototype(),
        Value::ModuleNamespace(_) => None,
        _ => None,
    }
}

fn instance_of(value: &Value, constructor: &Value) -> Result<bool, JsError> {
    let mut actual_constructor = constructor.clone();

    for _ in 0..MAX_PROTOTYPE_CHAIN_DEPTH {
        let next = match &actual_constructor {
            Value::NativeFunction(function) => match &function.kind {
                NativeFunctionKind::BoundFunction { target, .. } => Some(target.clone()),
                _ => None,
            },
            _ => None,
        };

        match next {
            Some(target) => actual_constructor = target,
            None => break,
        }
    }

    if matches!(
        &actual_constructor,
        Value::NativeFunction(function)
            if matches!(&function.kind, NativeFunctionKind::BoundFunction { .. })
    ) {
        return Err(JsError::LimitExceeded("bound function chain depth"));
    }

    let target_prototype = match &actual_constructor {
        Value::Function(function) => function.prototype.borrow().clone(),
        Value::NativeFunction(_) => get_property(&actual_constructor, "prototype")?,
        _ => {
            return Err(JsError::Type(
                "Right operand of 'instanceof' must be a function".into(),
            ));
        }
    };

    if !is_object_like(&target_prototype) {
        return Err(JsError::Type(
            "Constructor has a non-object prototype".into(),
        ));
    }

    if !is_object_like(value) {
        return Ok(false);
    }

    let mut current = object_prototype(value);

    for _ in 0..MAX_PROTOTYPE_CHAIN_DEPTH {
        let Some(prototype) = current else {
            return Ok(false);
        };

        if prototype == target_prototype {
            return Ok(true);
        }

        current = object_prototype(&prototype);
    }

    Err(JsError::LimitExceeded("prototype chain depth"))
}

fn has_property(object: &Value, property: &str) -> Result<bool, JsError> {
    has_property_at_depth(object, property, 0)
}

fn has_property_at_depth(object: &Value, property: &str, depth: usize) -> Result<bool, JsError> {
    if depth > MAX_PROTOTYPE_CHAIN_DEPTH {
        return Err(JsError::LimitExceeded("prototype chain depth"));
    }

    match object {
        Value::Object(object) => {
            let (present, prototype) = {
                let object = object.borrow();
                (
                    object.properties.contains_key(property)
                        || object.accessors.contains_key(property),
                    object.prototype.clone(),
                )
            };

            if present {
                Ok(true)
            } else if let Some(prototype) = prototype {
                has_property_at_depth(&prototype, property, depth + 1)
            } else {
                Ok(false)
            }
        }

        Value::Array(array) => {
            let own = property == "length"
                || matches!(
                    property,
                    "push" | "pop" | "some" | "find" | "shift" | "indexOf"
                )
                || array.properties.borrow().contains_key(property)
                || array_index(property).is_some_and(|index| {
                    index < array.elements.borrow().len() && !array.holes.borrow().contains(&index)
                });

            if own {
                Ok(true)
            } else if let Some(prototype) = object_prototype(object) {
                has_property_at_depth(&prototype, property, depth + 1)
            } else {
                Ok(false)
            }
        }

        Value::Function(function) => {
            let own = function.properties.borrow().contains_key(property)
                || matches!(property, "prototype" | "name" | "length")
                || (function.object_prototype.borrow().is_none()
                    && matches!(property, "call" | "apply" | "toString"));

            if own {
                Ok(true)
            } else if let Some(prototype) = object_prototype(object) {
                has_property_at_depth(&prototype, property, depth + 1)
            } else {
                Ok(false)
            }
        }

        Value::NativeFunction(function) => {
            let own = function.properties.borrow().contains_key(property)
                || matches!(property, "name" | "length")
                || (function.object_prototype.borrow().is_none() && property == "toString")
                || (function.name == "Date" && property == "now")
                || (function.name == "Object"
                    && matches!(
                        property,
                        "create"
                            | "getPrototypeOf"
                            | "keys"
                            | "getOwnPropertyNames"
                            | "getOwnPropertyDescriptor"
                            | "defineProperty"
                            | "defineProperties"
                            | "freeze"
                            | "isFrozen"
                            | "isExtensible"
                            | "setPrototypeOf"
                    ))
                || (property == "prototype"
                    && matches!(
                        &function.kind,
                        NativeFunctionKind::ArrayConstructor(_)
                            | NativeFunctionKind::Uint8ArrayConstructor(_)
                    ))
                || (property == "BYTES_PER_ELEMENT"
                    && matches!(&function.kind, NativeFunctionKind::Uint8ArrayConstructor(_)));

            if own {
                Ok(true)
            } else if let Some(prototype) = object_prototype(object) {
                has_property_at_depth(&prototype, property, depth + 1)
            } else {
                Ok(false)
            }
        }

        Value::HostObject(host) => {
            if host.has_property(property)? {
                Ok(true)
            } else if let Some(prototype) = host.prototype() {
                has_property_at_depth(&prototype, property, depth + 1)
            } else {
                Ok(false)
            }
        }

        Value::ModuleNamespace(namespace) => {
            Ok(!matches!(namespace.get(property)?, Value::Undefined))
        }

        _ => Err(JsError::Type(
            "Right operand of 'in' must be an object".into(),
        )),
    }
}

fn delete_property(object: &Value, property: &str) -> Result<bool, JsError> {
    if is_object_like(object) && object_is_frozen(object)? {
        return Ok(false);
    }

    match object {
        Value::Object(object) => {
            let mut object = object.borrow_mut();
            if let Some(descriptor) = object.accessors.get(property) {
                if !descriptor.configurable {
                    return Ok(false);
                }
                object.accessors.remove(property);
                return Ok(true);
            }
            object.properties.remove(property);
            object.non_enumerable.remove(property);
            Ok(true)
        }
        Value::Array(array) => {
            if property == "length" {
                return Ok(false);
            }

            if let Some(index) = array_index(property) {
                if index < array.elements.borrow().len() {
                    array.holes.borrow_mut().insert(index);
                }
                array.non_enumerable.borrow_mut().remove(property);
                return Ok(true);
            }

            array.properties.borrow_mut().remove(property);
            array.non_enumerable.borrow_mut().remove(property);
            Ok(true)
        }

        Value::HostObject(host) => host.delete(property),

        Value::ModuleNamespace(_) => Ok(false),

        Value::Function(function) => {
            if matches!(property, "prototype" | "name" | "length") {
                return Ok(false);
            }
            function.properties.borrow_mut().remove(property);
            function.non_enumerable.borrow_mut().remove(property);
            Ok(true)
        }

        Value::NativeFunction(function) => {
            if matches!(property, "name" | "length" | "prototype") {
                return Ok(false);
            }
            function.properties.borrow_mut().remove(property);
            function.non_enumerable.borrow_mut().remove(property);
            Ok(true)
        }

        Value::Null | Value::Undefined => Err(JsError::Type(format!(
            "Cannot delete properties of {}",
            object.to_js_string()
        ))),

        Value::Boolean(_) | Value::Number(_) | Value::String(_) => Ok(true),
    }
}

fn set_property(
    object: &Value,
    property: &str,
    value: Value,
    property_limit: usize,
) -> Result<(), JsError> {
    if is_object_like(object) && object_is_frozen(object)? {
        return Err(JsError::Type("Cannot modify a frozen object".into()));
    }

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

                let previous_length = array.elements.borrow().len();
                array
                    .elements
                    .borrow_mut()
                    .resize(length as usize, Value::Undefined);
                let mut holes = array.holes.borrow_mut();
                if length as usize > previous_length {
                    holes.extend(previous_length..length as usize);
                } else {
                    holes.retain(|index| *index < length as usize);
                }

                return Ok(());
            }

            if let Some(index) = array_index(property) {
                if index >= MAX_ARRAY_LENGTH {
                    return Err(JsError::LimitExceeded("array length"));
                }

                {
                    let mut elements = array.elements.borrow_mut();

                    if index >= elements.len() {
                        elements.resize(index + 1, Value::Undefined);
                    }

                    elements[index] = value;
                }

                array.holes.borrow_mut().remove(&index);
                return Ok(());
            }

            let mut properties = array.properties.borrow_mut();

            if !properties.contains_key(property) && properties.len() >= property_limit {
                return Err(JsError::LimitExceeded("object properties"));
            }

            properties.insert(property.into(), value);
            Ok(())
        }

        Value::Function(function) if property == "prototype" => {
            *function.prototype.borrow_mut() = value;
            Ok(())
        }

        Value::Function(function) => {
            let mut properties = function.properties.borrow_mut();
            if !properties.contains_key(property) && properties.len() >= property_limit {
                return Err(JsError::LimitExceeded("function properties"));
            }
            properties.insert(property.to_owned(), value);
            Ok(())
        }

        Value::NativeFunction(function) if property == "prototype" => match &function.kind {
            NativeFunctionKind::ArrayConstructor(prototype)
            | NativeFunctionKind::Uint8ArrayConstructor(prototype)
            | NativeFunctionKind::SetConstructor(prototype)
            | NativeFunctionKind::MapConstructor(prototype)
            | NativeFunctionKind::WeakMapConstructor(prototype) => {
                *prototype.borrow_mut() = value;
                Ok(())
            }
            _ => Err(JsError::Type(format!(
                "Cannot set native function property '{property}'"
            ))),
        },

        Value::NativeFunction(function) => {
            if matches!(property, "name" | "length") {
                return Err(JsError::Type(format!(
                    "Cannot set native function property '{property}'"
                )));
            }

            let mut properties = function.properties.borrow_mut();
            if !properties.contains_key(property) && properties.len() >= property_limit {
                return Err(JsError::LimitExceeded("native function properties"));
            }
            properties.insert(property.to_owned(), value);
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
            Value::NativeFunction(function) => call_native_function(
                function,
                arguments,
                Value::Undefined,
                self.runtime,
                self.budget,
            ),
            other => {
                report_non_callable("CallContext::call_value", &other);
                Err(JsError::Type("Value is not callable".into()))
            }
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
                call_native_function(function, arguments, Value::Undefined, runtime, budget)?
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

fn call_array_for_each(
    array: &Rc<ArrayValue>,
    arguments: &[Value],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    let callback = arguments
        .first()
        .ok_or_else(|| JsError::Type("Array.forEach requires a callback".into()))?;

    if !matches!(callback, Value::Function(_) | Value::NativeFunction(_)) {
        return Err(JsError::Type("Array callback is not callable".into()));
    }

    let this_arg = arguments.get(1).cloned().unwrap_or(Value::Undefined);

    // ECMAScript captures length once, but checks each indexed property as
    // iteration proceeds so deletions and value changes are observed.
    let initial_length = array.elements.borrow().len();

    for index in 0..initial_length {
        Runtime::tick(budget)?;

        let value = {
            let elements = array.elements.borrow();
            if index >= elements.len() || array.holes.borrow().contains(&index) {
                None
            } else {
                elements.get(index).cloned()
            }
        };

        if let Some(value) = value {
            runtime.call_with_this(
                callback.clone(),
                this_arg.clone(),
                vec![
                    value,
                    Value::Number(index as f64),
                    Value::Array(array.clone()),
                ],
                budget,
            )?;
        }
    }

    Ok(Value::Undefined)
}

fn call_array_filter(
    array: &Rc<ArrayValue>,
    arguments: &[Value],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    let callback = arguments
        .first()
        .ok_or_else(|| JsError::Type("Array.filter requires a callback".into()))?;

    if !matches!(callback, Value::Function(_) | Value::NativeFunction(_)) {
        return Err(JsError::Type("Array callback is not callable".into()));
    }

    let this_arg = arguments.get(1).cloned().unwrap_or(Value::Undefined);
    let initial_length = array.elements.borrow().len();
    let mut filtered_elements = Vec::new();

    for index in 0..initial_length {
        Runtime::tick(budget)?;

        // Filter skips holes and observes mutations to not-yet-visited
        // indices while retaining the length captured at method entry.
        let value = {
            let elements = array.elements.borrow();
            if index >= elements.len() || array.holes.borrow().contains(&index) {
                None
            } else {
                elements.get(index).cloned()
            }
        };

        if let Some(value) = value {
            let selected = runtime.call_with_this(
                callback.clone(),
                this_arg.clone(),
                vec![
                    value.clone(),
                    Value::Number(index as f64),
                    Value::Array(array.clone()),
                ],
                budget,
            )?;

            if selected.is_truthy() {
                if filtered_elements.len() >= MAX_ARRAY_LENGTH {
                    return Err(JsError::LimitExceeded("array length"));
                }
                filtered_elements.push(value);
            }
        }
    }

    Ok(Value::Array(Rc::new(ArrayValue {
        elements: RefCell::new(filtered_elements),
        properties: RefCell::new(HashMap::new()),
        holes: RefCell::new(HashSet::new()),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        prototype: RefCell::new(array.prototype.borrow().clone()),
    })))
}

fn call_array_map(
    array: &Rc<ArrayValue>,
    arguments: &[Value],
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    let callback = arguments
        .first()
        .ok_or_else(|| JsError::Type("Array.map requires a callback".into()))?;

    if !matches!(callback, Value::Function(_) | Value::NativeFunction(_)) {
        return Err(JsError::Type("Array callback is not callable".into()));
    }

    let this_arg = arguments.get(1).cloned().unwrap_or(Value::Undefined);

    // Capture the original length. As with forEach, each index is checked
    // when reached so deleting or updating later elements affects the result.
    let initial_length = array.elements.borrow().len();
    if initial_length > MAX_ARRAY_LENGTH {
        return Err(JsError::LimitExceeded("array length"));
    }

    let mut mapped_elements = vec![Value::Undefined; initial_length];
    let mut mapped_holes: HashSet<usize> = (0..initial_length).collect();

    for (index, mapped_slot) in mapped_elements.iter_mut().enumerate() {
        Runtime::tick(budget)?;

        let value = {
            let elements = array.elements.borrow();
            if index >= elements.len() || array.holes.borrow().contains(&index) {
                None
            } else {
                elements.get(index).cloned()
            }
        };

        if let Some(value) = value {
            let mapped = runtime.call_with_this(
                callback.clone(),
                this_arg.clone(),
                vec![
                    value,
                    Value::Number(index as f64),
                    Value::Array(array.clone()),
                ],
                budget,
            )?;

            *mapped_slot = mapped;
            mapped_holes.remove(&index);
        }
    }

    Ok(Value::Array(Rc::new(ArrayValue {
        elements: RefCell::new(mapped_elements),
        properties: RefCell::new(HashMap::new()),
        holes: RefCell::new(mapped_holes),
        frozen: std::cell::Cell::new(false),
        non_enumerable: RefCell::new(HashSet::new()),
        prototype: RefCell::new(array.prototype.borrow().clone()),
    })))
}

fn array_from_constructor_arguments(
    arguments: &[Value],
    prototype: Value,
) -> Result<Value, JsError> {
    if let [Value::Number(length)] = arguments {
        if !length.is_finite()
            || *length < 0.0
            || length.fract() != 0.0
            || *length > MAX_ARRAY_LENGTH as f64
        {
            return Err(JsError::Type("Invalid array length".into()));
        }

        let length = *length as usize;
        let mut holes = HashSet::with_capacity(length);
        holes.extend(0..length);

        return Ok(Value::Array(Rc::new(ArrayValue {
            elements: RefCell::new(vec![Value::Undefined; length]),
            properties: RefCell::new(HashMap::new()),
            holes: RefCell::new(holes),
            frozen: std::cell::Cell::new(false),
            non_enumerable: RefCell::new(HashSet::new()),
            prototype: RefCell::new(Some(prototype.clone())),
        })));
    }

    let array = Value::array(arguments.to_vec())?;
    if let Value::Array(array_value) = &array {
        *array_value.prototype.borrow_mut() = Some(prototype);
    }
    Ok(array)
}

fn function_apply_arguments(value: &Value, budget: &mut usize) -> Result<Vec<Value>, JsError> {
    if !is_object_like(value) {
        return Err(JsError::Type(
            "Function.apply argument list must be an object".into(),
        ));
    }

    let raw_length = get_property(value, "length")?.to_number();
    let length = if raw_length.is_nan() || raw_length <= 0.0 {
        0
    } else {
        if !raw_length.is_finite() || raw_length > MAX_ARRAY_LENGTH as f64 {
            return Err(JsError::LimitExceeded("function argument count"));
        }
        raw_length.trunc() as usize
    };

    let mut values = Vec::with_capacity(length);
    for index in 0..length {
        Runtime::tick(budget)?;
        values.push(get_property(value, &index.to_string())?);
    }
    Ok(values)
}

fn call_native_function(
    function: Rc<NativeFunctionValue>,
    arguments: Vec<Value>,
    this_value: Value,
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    let result = match &function.kind {
        NativeFunctionKind::ArrayPush(array) => {
            if array.frozen.get() {
                return Err(JsError::Type("Cannot modify a frozen array".into()));
            }
            let mut elements = array.elements.borrow_mut();

            if elements.len().saturating_add(arguments.len()) > MAX_ARRAY_LENGTH {
                return Err(JsError::LimitExceeded("array length"));
            }

            let previous_length = elements.len();
            elements.extend(arguments);
            let new_length = elements.len();
            drop(elements);

            array
                .holes
                .borrow_mut()
                .retain(|index| *index < previous_length);

            Ok(Value::Number(new_length as f64))
        }

        NativeFunctionKind::ArrayPop(array) => {
            if array.frozen.get() {
                return Err(JsError::Type("Cannot modify a frozen array".into()));
            }
            let mut elements = array.elements.borrow_mut();
            let previous_length = elements.len();
            let value = elements.pop().unwrap_or(Value::Undefined);
            drop(elements);

            if previous_length > 0 {
                array.holes.borrow_mut().remove(&(previous_length - 1));
            }

            Ok(value)
        }
        NativeFunctionKind::ArrayPrototypeShift => match this_value {
            Value::Array(array) => array_shift(&array),
            _ => Err(JsError::Type(
                "Array.prototype.shift called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::ArrayPrototypeIndexOf => match this_value {
            Value::Array(array) => array_index_of(&array, &arguments),
            _ => Err(JsError::Type(
                "Array.prototype.indexOf called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::ArrayPrototypeIncludes => {
            array_includes(&this_value, &arguments, runtime, budget)
        }
        NativeFunctionKind::ArrayPrototypeSplice => match this_value {
            Value::Array(array) => array_splice(&array, &arguments),
            _ => Err(JsError::Type(
                "Array.prototype.splice called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::ArrayPrototypeSlice => match this_value {
            Value::Array(array) => array_slice(&array, &arguments),
            _ => Err(JsError::Type(
                "Array.prototype.slice called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::ArrayPrototypeConcat => match this_value {
            Value::Array(array) => array_concat(&array, &arguments),
            _ => Err(JsError::Type(
                "Array.prototype.concat called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::ArrayPrototypeJoin => {
            array_join(&this_value, &arguments, runtime, budget)
        }
        NativeFunctionKind::ArrayPrototypeForEach => match this_value {
            Value::Array(array) => call_array_for_each(&array, &arguments, runtime, budget),
            _ => Err(JsError::Type(
                "Array.prototype.forEach called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::ArrayPrototypeMap => match this_value {
            Value::Array(array) => call_array_map(&array, &arguments, runtime, budget),
            _ => Err(JsError::Type(
                "Array.prototype.map called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::ArrayPrototypeFilter => match this_value {
            Value::Array(array) => call_array_filter(&array, &arguments, runtime, budget),
            _ => Err(JsError::Type(
                "Array.prototype.filter called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::ArrayPrototypeSort => match this_value {
            Value::Array(array) => array_sort(&array, &arguments, runtime, budget),
            _ => Err(JsError::Type(
                "Array.prototype.sort called on incompatible receiver".into(),
            )),
        },

        NativeFunctionKind::SetPrototypeAdd => {
            let host = match this_value {
                Value::HostObject(host) => host,
                _ => {
                    return Err(JsError::Type(
                        "Set.prototype.add called on incompatible receiver".into(),
                    ));
                }
            };
            let set = host
                .as_any()
                .downcast_ref::<SetHostObject>()
                .ok_or_else(|| {
                    JsError::Type("Set.prototype.add called on incompatible receiver".into())
                })?;
            set.add(arguments.first().cloned().unwrap_or(Value::Undefined))?;
            Ok(Value::HostObject(host))
        }
        NativeFunctionKind::SetPrototypeHas => {
            let host = match this_value {
                Value::HostObject(host) => host,
                _ => {
                    return Err(JsError::Type(
                        "Set.prototype.has called on incompatible receiver".into(),
                    ));
                }
            };
            let set = host
                .as_any()
                .downcast_ref::<SetHostObject>()
                .ok_or_else(|| {
                    JsError::Type("Set.prototype.has called on incompatible receiver".into())
                })?;
            Ok(Value::Boolean(
                set.has(arguments.first().unwrap_or(&Value::Undefined)),
            ))
        }
        NativeFunctionKind::SetPrototypeDelete => {
            let host = match this_value {
                Value::HostObject(host) => host,
                _ => {
                    return Err(JsError::Type(
                        "Set.prototype.delete called on incompatible receiver".into(),
                    ));
                }
            };
            let set = host
                .as_any()
                .downcast_ref::<SetHostObject>()
                .ok_or_else(|| {
                    JsError::Type("Set.prototype.delete called on incompatible receiver".into())
                })?;
            Ok(Value::Boolean(set.delete_value(
                arguments.first().unwrap_or(&Value::Undefined),
            )))
        }
        NativeFunctionKind::SetPrototypeClear => {
            let host = match this_value {
                Value::HostObject(host) => host,
                _ => {
                    return Err(JsError::Type(
                        "Set.prototype.clear called on incompatible receiver".into(),
                    ));
                }
            };
            let set = host
                .as_any()
                .downcast_ref::<SetHostObject>()
                .ok_or_else(|| {
                    JsError::Type("Set.prototype.clear called on incompatible receiver".into())
                })?;
            set.clear_values();
            Ok(Value::Undefined)
        }

        NativeFunctionKind::SetPrototypeForEach => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<SetHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "Set.prototype.forEach called on incompatible receiver".into(),
                    ));
                }
            };
            let callback = arguments
                .first()
                .cloned()
                .ok_or_else(|| JsError::Type("Set.forEach requires a callback".into()))?;
            if !matches!(callback, Value::Function(_) | Value::NativeFunction(_)) {
                return Err(JsError::Type("Set.forEach callback is not callable".into()));
            }
            let values = host
                .as_any()
                .downcast_ref::<SetHostObject>()
                .unwrap()
                .values
                .borrow()
                .clone();
            let this_arg = arguments.get(1).cloned().unwrap_or(Value::Undefined);
            for value in values {
                Runtime::tick(budget)?;
                runtime.call_with_this(
                    callback.clone(),
                    this_arg.clone(),
                    vec![value.clone(), value, Value::HostObject(host.clone())],
                    budget,
                )?;
            }
            Ok(Value::Undefined)
        }
        NativeFunctionKind::MapPrototypeSet => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<MapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "Map.prototype.set called on incompatible receiver".into(),
                    ));
                }
            };
            host.as_any()
                .downcast_ref::<MapHostObject>()
                .unwrap()
                .set_value(
                    arguments.first().cloned().unwrap_or(Value::Undefined),
                    arguments.get(1).cloned().unwrap_or(Value::Undefined),
                )?;
            Ok(Value::HostObject(host))
        }
        NativeFunctionKind::MapPrototypeGet => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<MapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "Map.prototype.get called on incompatible receiver".into(),
                    ));
                }
            };
            Ok(host
                .as_any()
                .downcast_ref::<MapHostObject>()
                .unwrap()
                .get_value(arguments.first().unwrap_or(&Value::Undefined)))
        }
        NativeFunctionKind::MapPrototypeHas => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<MapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "Map.prototype.has called on incompatible receiver".into(),
                    ));
                }
            };
            Ok(Value::Boolean(
                host.as_any()
                    .downcast_ref::<MapHostObject>()
                    .unwrap()
                    .has_value(arguments.first().unwrap_or(&Value::Undefined)),
            ))
        }
        NativeFunctionKind::MapPrototypeDelete => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<MapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "Map.prototype.delete called on incompatible receiver".into(),
                    ));
                }
            };
            Ok(Value::Boolean(
                host.as_any()
                    .downcast_ref::<MapHostObject>()
                    .unwrap()
                    .delete_value(arguments.first().unwrap_or(&Value::Undefined)),
            ))
        }
        NativeFunctionKind::MapPrototypeClear => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<MapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "Map.prototype.clear called on incompatible receiver".into(),
                    ));
                }
            };
            host.as_any()
                .downcast_ref::<MapHostObject>()
                .unwrap()
                .clear_values();
            Ok(Value::Undefined)
        }
        NativeFunctionKind::MapPrototypeForEach => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<MapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "Map.prototype.forEach called on incompatible receiver".into(),
                    ));
                }
            };
            let callback = arguments
                .first()
                .cloned()
                .ok_or_else(|| JsError::Type("Map.forEach requires a callback".into()))?;
            if !matches!(callback, Value::Function(_) | Value::NativeFunction(_)) {
                return Err(JsError::Type("Map.forEach callback is not callable".into()));
            }
            let entries = host
                .as_any()
                .downcast_ref::<MapHostObject>()
                .unwrap()
                .entries
                .borrow()
                .clone();
            let this_arg = arguments.get(1).cloned().unwrap_or(Value::Undefined);
            for (key, value) in entries {
                Runtime::tick(budget)?;
                runtime.call_with_this(
                    callback.clone(),
                    this_arg.clone(),
                    vec![value, key, Value::HostObject(host.clone())],
                    budget,
                )?;
            }
            Ok(Value::Undefined)
        }
        NativeFunctionKind::WeakMapPrototypeSet => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<WeakMapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "WeakMap.prototype.set called on incompatible receiver".into(),
                    ));
                }
            };
            host.as_any()
                .downcast_ref::<WeakMapHostObject>()
                .unwrap()
                .set_value(
                    arguments.first().cloned().unwrap_or(Value::Undefined),
                    arguments.get(1).cloned().unwrap_or(Value::Undefined),
                )?;
            Ok(Value::HostObject(host))
        }
        NativeFunctionKind::WeakMapPrototypeGet => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<WeakMapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "WeakMap.prototype.get called on incompatible receiver".into(),
                    ));
                }
            };
            Ok(host
                .as_any()
                .downcast_ref::<WeakMapHostObject>()
                .unwrap()
                .get_value(arguments.first().unwrap_or(&Value::Undefined)))
        }
        NativeFunctionKind::WeakMapPrototypeHas => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<WeakMapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "WeakMap.prototype.has called on incompatible receiver".into(),
                    ));
                }
            };
            Ok(Value::Boolean(
                host.as_any()
                    .downcast_ref::<WeakMapHostObject>()
                    .unwrap()
                    .has_value(arguments.first().unwrap_or(&Value::Undefined)),
            ))
        }
        NativeFunctionKind::WeakMapPrototypeDelete => {
            let host = match this_value {
                Value::HostObject(host) if host.as_any().is::<WeakMapHostObject>() => host,
                _ => {
                    return Err(JsError::Type(
                        "WeakMap.prototype.delete called on incompatible receiver".into(),
                    ));
                }
            };
            Ok(Value::Boolean(
                host.as_any()
                    .downcast_ref::<WeakMapHostObject>()
                    .unwrap()
                    .delete_value(arguments.first().unwrap_or(&Value::Undefined)),
            ))
        }
        NativeFunctionKind::ArrayBufferPrototypeSlice => match this_value {
            Value::HostObject(host) => {
                let buffer = host
                    .as_any()
                    .downcast_ref::<ArrayBufferHostObject>()
                    .ok_or_else(|| {
                        JsError::Type(
                            "ArrayBuffer.prototype.slice called on incompatible receiver".into(),
                        )
                    })?;
                array_buffer_slice(buffer, &arguments)
            }
            _ => Err(JsError::Type(
                "ArrayBuffer.prototype.slice called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::Uint8ArrayPrototypeSlice => match this_value {
            Value::HostObject(host) => {
                let array = host
                    .as_any()
                    .downcast_ref::<Uint8ArrayHostObject>()
                    .ok_or_else(|| {
                        JsError::Type(
                            "Uint8Array.prototype.slice called on incompatible receiver".into(),
                        )
                    })?;
                uint8_array_slice(array, &arguments)
            }
            _ => Err(JsError::Type(
                "Uint8Array.prototype.slice called on incompatible receiver".into(),
            )),
        },

        NativeFunctionKind::Uint32ArrayPrototypeSlice => match this_value {
            Value::HostObject(host) => {
                let array = host
                    .as_any()
                    .downcast_ref::<Uint32ArrayHostObject>()
                    .ok_or_else(|| {
                        JsError::Type(
                            "Uint32Array.prototype.slice called on incompatible receiver".into(),
                        )
                    })?;
                uint32_array_slice(array, &arguments)
            }
            _ => Err(JsError::Type(
                "Uint32Array.prototype.slice called on incompatible receiver".into(),
            )),
        },

        NativeFunctionKind::Float32ArrayPrototypeSlice => match this_value {
            Value::HostObject(host) => {
                let array = host
                    .as_any()
                    .downcast_ref::<Float32ArrayHostObject>()
                    .ok_or_else(|| {
                        JsError::Type(
                            "Float32Array.prototype.slice called on incompatible receiver".into(),
                        )
                    })?;
                float32_array_slice(array, &arguments)
            }
            _ => Err(JsError::Type(
                "Float32Array.prototype.slice called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::Float64ArrayPrototypeSlice => match this_value {
            Value::HostObject(host) => {
                let array = host
                    .as_any()
                    .downcast_ref::<Float64ArrayHostObject>()
                    .ok_or_else(|| {
                        JsError::Type(
                            "Float64Array.prototype.slice called on incompatible receiver".into(),
                        )
                    })?;
                float64_array_slice(array, &arguments)
            }
            _ => Err(JsError::Type(
                "Float64Array.prototype.slice called on incompatible receiver".into(),
            )),
        },

        NativeFunctionKind::TypedArraySet => {
            let target = typed_array_info(&this_value)?;
            typed_array_set(&target, &arguments)
        }
        NativeFunctionKind::TypedArraySubarray => {
            let target = typed_array_info(&this_value)?;
            typed_array_subarray(&target, &arguments)
        }
        NativeFunctionKind::DataViewGet(kind) => match this_value {
            Value::HostObject(host) => {
                let view = host
                    .as_any()
                    .downcast_ref::<DataViewHostObject>()
                    .ok_or_else(|| {
                        JsError::Type("DataView getter called on incompatible receiver".into())
                    })?;
                data_view_get(view, *kind, &arguments)
            }
            _ => Err(JsError::Type(
                "DataView getter called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::DataViewSet(kind) => match this_value {
            Value::HostObject(host) => {
                let view = host
                    .as_any()
                    .downcast_ref::<DataViewHostObject>()
                    .ok_or_else(|| {
                        JsError::Type("DataView setter called on incompatible receiver".into())
                    })?;
                data_view_set(view, *kind, &arguments)
            }
            _ => Err(JsError::Type(
                "DataView setter called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::StringMatch(string) => {
            string_match(string, &arguments, runtime.array_prototype()?)
        }

        NativeFunctionKind::StringPrototypeMatch => match this_value {
            Value::Undefined | Value::Null => Err(JsError::Type(
                "String.prototype.match called on null or undefined".into(),
            )),
            value => string_match(
                &value.to_js_string(),
                &arguments,
                runtime.array_prototype()?,
            ),
        },
        NativeFunctionKind::StringCharAt(string) => Ok(string_char_at(string, &arguments)),
        NativeFunctionKind::StringCharCodeAt(string) => Ok(string_char_code_at(string, &arguments)),
        NativeFunctionKind::StringIndexOf(string) => Ok(string_index_of(string, &arguments)),
        NativeFunctionKind::StringLastIndexOf(string) => {
            Ok(string_last_index_of(string, &arguments))
        }
        NativeFunctionKind::StringSlice(string) => Ok(string_slice(string, &arguments)),
        NativeFunctionKind::StringPrototypeSlice => match this_value {
            Value::Undefined | Value::Null => Err(JsError::Type(
                "String.prototype.slice called on null or undefined".into(),
            )),
            value => Ok(string_slice(&value.to_js_string(), &arguments)),
        },
        NativeFunctionKind::StringSubstring(string) => Ok(string_substring(string, &arguments)),
        NativeFunctionKind::StringPrototypeSubstring => match this_value {
            Value::Undefined | Value::Null => Err(JsError::Type(
                "String.prototype.substring called on null or undefined".into(),
            )),
            value => Ok(string_substring(&value.to_js_string(), &arguments)),
        },
        NativeFunctionKind::StringToLowerCase(string) => Ok(Value::String(string.to_lowercase())),
        NativeFunctionKind::StringToUpperCase(string) => Ok(Value::String(string.to_uppercase())),
        NativeFunctionKind::FunctionPrototypeCall => {
            if !matches!(&this_value, Value::Function(_) | Value::NativeFunction(_)) {
                return Err(JsError::Type(
                    "Function.prototype.call called on a non-callable receiver".into(),
                ));
            }

            let requested_this = arguments.first().cloned().unwrap_or(Value::Undefined);
            let forwarded = arguments.into_iter().skip(1).collect();

            runtime.call_with_this(this_value, requested_this, forwarded, budget)
        }
        NativeFunctionKind::FunctionPrototypeApply => {
            if !matches!(&this_value, Value::Function(_) | Value::NativeFunction(_)) {
                return Err(JsError::Type(
                    "Function.prototype.apply called on a non-callable receiver".into(),
                ));
            }

            let requested_this = arguments.first().cloned().unwrap_or(Value::Undefined);
            let forwarded = match arguments.get(1) {
                None | Some(Value::Null) | Some(Value::Undefined) => Vec::new(),
                Some(array_like) => function_apply_arguments(array_like, budget)?,
            };

            runtime.call_with_this(this_value, requested_this, forwarded, budget)
        }
        NativeFunctionKind::FunctionPrototypeBind => {
            if !matches!(&this_value, Value::Function(_) | Value::NativeFunction(_)) {
                return Err(JsError::Type(
                    "Function.prototype.bind called on a non-callable receiver".into(),
                ));
            }

            Ok(create_bound_function(this_value, arguments))
        }
        NativeFunctionKind::FunctionPrototypeToString => match this_value {
            Value::Function(_) | Value::NativeFunction(_) => {
                Ok(Value::String(this_value.to_js_string()))
            }
            _ => Err(JsError::Type(
                "Function.prototype.toString called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::StringPrototypeToString => match this_value {
            Value::String(value) => Ok(Value::String(value)),
            _ => Err(JsError::Type(
                "String.prototype.toString called on incompatible receiver".into(),
            )),
        },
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
        NativeFunctionKind::FunctionCall(target) => {
            let this_value = arguments.first().cloned().unwrap_or(Value::Undefined);
            let forwarded = arguments.into_iter().skip(1).collect();
            runtime.call_with_this(target.clone(), this_value, forwarded, budget)
        }
        NativeFunctionKind::FunctionApply(target) => {
            let this_value = arguments.first().cloned().unwrap_or(Value::Undefined);
            let forwarded = match arguments.get(1) {
                None | Some(Value::Null) | Some(Value::Undefined) => Vec::new(),
                Some(array_like) => function_apply_arguments(array_like, budget)?,
            };
            runtime.call_with_this(target.clone(), this_value, forwarded, budget)
        }
        NativeFunctionKind::FunctionBind(target) => {
            Ok(create_bound_function(target.clone(), arguments))
        }
        NativeFunctionKind::BoundFunction {
            target,
            bound_this,
            bound_arguments,
        } => {
            let mut forwarded = bound_arguments.clone();
            forwarded.extend(arguments);
            runtime.call_with_this(target.clone(), bound_this.clone(), forwarded, budget)
        }
        NativeFunctionKind::StringReplace(string) => {
            string_replace(string, &arguments, runtime, budget)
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
                holes: RefCell::new(HashSet::new()),
                frozen: std::cell::Cell::new(false),
                non_enumerable: RefCell::new(HashSet::new()),
                prototype: RefCell::new(None),
            })))
        }
        NativeFunctionKind::ObjectPrototypeHasOwnProperty => {
            let property = arguments
                .first()
                .map(Value::to_js_string)
                .unwrap_or_else(|| "undefined".to_owned());
            Ok(Value::Boolean(object_has_own_property(
                &this_value,
                &property,
            )?))
        }
        NativeFunctionKind::ObjectPrototypeIsPrototypeOf => {
            if matches!(this_value, Value::Null | Value::Undefined) {
                return Err(JsError::Type(
                    "Object.prototype.isPrototypeOf called on null or undefined".into(),
                ));
            }

            let Some(candidate) = arguments.first() else {
                return Ok(Value::Boolean(false));
            };

            if !is_object_like(candidate) || !is_object_like(&this_value) {
                return Ok(Value::Boolean(false));
            }

            let mut current = object_prototype(candidate);

            for _ in 0..MAX_PROTOTYPE_CHAIN_DEPTH {
                let Some(prototype) = current else {
                    return Ok(Value::Boolean(false));
                };

                if prototype == this_value {
                    return Ok(Value::Boolean(true));
                }

                current = object_prototype(&prototype);
            }

            Err(JsError::LimitExceeded("prototype chain depth"))
        }
        NativeFunctionKind::ObjectPrototypePropertyIsEnumerable => {
            let property = arguments
                .first()
                .map(Value::to_js_string)
                .unwrap_or_else(|| "undefined".to_owned());
            Ok(Value::Boolean(object_own_property_is_enumerable(
                &this_value,
                &property,
            )?))
        }
        NativeFunctionKind::ObjectConstructor => {
            object_from_constructor_arguments(&arguments, &runtime.object_prototype)
        }
        NativeFunctionKind::ObjectFreeze => {
            let target = arguments.first().cloned().unwrap_or(Value::Undefined);
            freeze_object_value(&target)?;
            Ok(target)
        }
        NativeFunctionKind::ObjectIsFrozen => {
            let target = arguments.first().cloned().unwrap_or(Value::Undefined);
            Ok(Value::Boolean(object_is_frozen(&target)?))
        }
        NativeFunctionKind::ObjectIsExtensible => {
            let target = arguments.first().cloned().unwrap_or(Value::Undefined);
            Ok(Value::Boolean(object_is_extensible(&target)))
        }
        NativeFunctionKind::ObjectSetPrototypeOf => object_set_prototype_of(&arguments),
        NativeFunctionKind::NumberConstructor => Ok(number_from_arguments(&arguments)),
        NativeFunctionKind::NumberPrototypeToString => {
            let Value::Number(number) = this_value else {
                return Err(JsError::Type(
                    "Number.prototype.toString called on incompatible receiver".into(),
                ));
            };

            let radix = match arguments.first() {
                None | Some(Value::Undefined) => 10,
                Some(value) => {
                    let radix = value.to_number();
                    if !radix.is_finite() {
                        return Err(JsError::Type(
                            "Number.prototype.toString radix must be between 2 and 36".into(),
                        ));
                    }
                    radix.trunc() as i32
                }
            };

            if !(2..=36).contains(&radix) {
                return Err(JsError::Type(
                    "Number.prototype.toString radix must be between 2 and 36".into(),
                ));
            }

            Ok(Value::String(number_to_radix_string(number, radix as u32)))
        }
        NativeFunctionKind::NumberPrototypeValueOf => match this_value {
            Value::Number(number) => Ok(Value::Number(number)),
            _ => Err(JsError::Type(
                "Number.prototype.valueOf called on incompatible receiver".into(),
            )),
        },
        NativeFunctionKind::RegExpConstructor => {
            let prototype = function.properties.borrow().get("prototype").cloned();
            regexp_from_arguments(&arguments, prototype, runtime.array_prototype()?)
        }
        NativeFunctionKind::RegExpPrototypeTest | NativeFunctionKind::RegExpPrototypeExec => {
            let method_name = if matches!(&function.kind, NativeFunctionKind::RegExpPrototypeTest) {
                "test"
            } else {
                "exec"
            };
            let Value::HostObject(host) = &this_value else {
                return Err(JsError::Type(format!(
                    "RegExp.prototype.{method_name} called on incompatible receiver"
                )));
            };
            if host.as_any().downcast_ref::<RegexHostObject>().is_none() {
                return Err(JsError::Type(format!(
                    "RegExp.prototype.{method_name} called on incompatible receiver"
                )));
            }
            let method = host.get(method_name)?;
            runtime.call_with_this(method, this_value.clone(), arguments, budget)
        }
        NativeFunctionKind::ObjectDefineProperty => {
            runtime.object_define_property_from_arguments(&arguments, budget)
        }
        NativeFunctionKind::ObjectDefineProperties => {
            runtime.object_define_properties_from_arguments(&arguments, budget)
        }
        NativeFunctionKind::ObjectGetOwnPropertyDescriptor => {
            runtime.object_get_own_property_descriptor_from_arguments(&arguments, budget)
        }
        NativeFunctionKind::ArrayConstructor(prototype) => {
            array_from_constructor_arguments(&arguments, prototype.borrow().clone())
        }
        NativeFunctionKind::Uint8ArrayConstructor(_) => {
            Err(JsError::Type("Uint8Array must be called with new".into()))
        }
        NativeFunctionKind::SetConstructor(_) => {
            Err(JsError::Type("Set must be called with new".into()))
        }
        NativeFunctionKind::MapConstructor(_) => {
            Err(JsError::Type("Map must be called with new".into()))
        }
        NativeFunctionKind::WeakMapConstructor(_) => {
            Err(JsError::Type("WeakMap must be called with new".into()))
        }
        NativeFunctionKind::Host(callback) => callback(&arguments),
        NativeFunctionKind::HostWithContext(callback) => {
            let mut context = CallContext { runtime, budget };
            callback(&arguments, &mut context)
        }
        NativeFunctionKind::HostConstructor(callback)
            if function.name == "Function" || is_error_constructor_name(&function.name) =>
        {
            callback(&arguments)
        }
        NativeFunctionKind::HostConstructor(_) => Err(JsError::Type(format!(
            "{} must be called with new",
            function.name
        ))),
        NativeFunctionKind::PromiseConstructor => {
            Err(JsError::Type("Promise must be called with new".into()))
        }
    };

    let value = result?;

    // Normalize fresh native array results, preserving existing prototypes
    // and results forwarded transparently from JavaScript functions.
    // Normalize only native operations that create fresh ordinary arrays.
    // Pass-through operations must preserve the returned array's prototype.
    let should_normalize =
        matches!(
            &function.kind,
            NativeFunctionKind::ArrayPrototypeSplice
                | NativeFunctionKind::ArrayPrototypeSlice
                | NativeFunctionKind::ArrayPrototypeConcat
                | NativeFunctionKind::ArrayPrototypeMap
                | NativeFunctionKind::ArrayPrototypeFilter
                | NativeFunctionKind::StringSplit(_)
                | NativeFunctionKind::StringMatch(_)
                | NativeFunctionKind::StringPrototypeMatch
                | NativeFunctionKind::RegExpPrototypeExec
        ) || (matches!(
            &function.kind,
            NativeFunctionKind::Host(_) | NativeFunctionKind::HostWithContext(_)
        ) && matches!(function.name.as_str(), "keys" | "getOwnPropertyNames"));

    if should_normalize {
        if let Value::Array(array) = &value {
            if array.prototype.borrow().is_none() {
                *array.prototype.borrow_mut() = Some(runtime.array_prototype()?);
            }
        }
    }

    Ok(value)
}

fn is_constructor_value(value: &Value) -> bool {
    let mut candidate = value.clone();

    for _ in 0..MAX_PROTOTYPE_CHAIN_DEPTH {
        match candidate {
            Value::Function(_) => return true,
            Value::NativeFunction(function) => match &function.kind {
                NativeFunctionKind::BoundFunction { target, .. } => {
                    candidate = target.clone();
                }
                NativeFunctionKind::HostConstructor(_)
                | NativeFunctionKind::RegExpConstructor
                | NativeFunctionKind::NumberConstructor
                | NativeFunctionKind::ArrayConstructor(_)
                | NativeFunctionKind::Uint8ArrayConstructor(_)
                | NativeFunctionKind::SetConstructor(_)
                | NativeFunctionKind::MapConstructor(_)
                | NativeFunctionKind::WeakMapConstructor(_)
                | NativeFunctionKind::ObjectConstructor
                | NativeFunctionKind::PromiseConstructor => return true,
                _ => return false,
            },
            _ => return false,
        }
    }

    false
}

fn construct_value(
    constructor: Value,
    arguments: Vec<Value>,
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    match constructor {
        Value::Function(function) => {
            let prototype = function.prototype.borrow().clone();
            let prototype = if is_object_like(&prototype) {
                Some(prototype)
            } else {
                Some(runtime.object_prototype.clone())
            };

            let instance = Value::Object(Rc::new(RefCell::new(ObjectValue {
                properties: HashMap::new(),
                accessors: HashMap::new(),
                prototype,
                frozen: std::cell::Cell::new(false),
                non_enumerable: HashSet::new(),
            })));

            let returned =
                runtime.call_function_with_this(function, arguments, instance.clone(), budget)?;

            if is_object_like(&returned) {
                Ok(returned)
            } else {
                Ok(instance)
            }
        }
        Value::NativeFunction(function) => {
            construct_native_function(function, arguments, runtime, budget)
        }
        _ => Err(JsError::Type("Value is not a constructor".into())),
    }
}

fn construct_native_function(
    function: Rc<NativeFunctionValue>,
    arguments: Vec<Value>,
    runtime: &mut Runtime,
    budget: &mut usize,
) -> Result<Value, JsError> {
    match &function.kind {
        NativeFunctionKind::ObjectConstructor => {
            object_from_constructor_arguments(&arguments, &runtime.object_prototype)
        }
        NativeFunctionKind::NumberConstructor => Ok(number_from_arguments(&arguments)),
        NativeFunctionKind::RegExpConstructor => {
            let prototype = function.properties.borrow().get("prototype").cloned();
            regexp_from_arguments(&arguments, prototype, runtime.array_prototype()?)
        }
        NativeFunctionKind::ArrayConstructor(prototype) => {
            array_from_constructor_arguments(&arguments, prototype.borrow().clone())
        }
        NativeFunctionKind::Uint8ArrayConstructor(prototype) => {
            let array_buffer_constructor = runtime
                .builtins
                .get("ArrayBuffer")
                .map(|binding| binding.borrow().value.clone())
                .ok_or_else(|| JsError::Type("ArrayBuffer constructor is unavailable".into()))?;
            let array_buffer_prototype = get_property(&array_buffer_constructor, "prototype")?;

            uint8_array_from_arguments(&arguments, prototype.clone(), Some(array_buffer_prototype))
        }
        NativeFunctionKind::SetConstructor(prototype) => {
            set_from_constructor_arguments(&arguments, prototype.borrow().clone())
        }
        NativeFunctionKind::MapConstructor(prototype) => {
            map_from_constructor_arguments(&arguments, prototype.borrow().clone())
        }
        NativeFunctionKind::WeakMapConstructor(prototype) => {
            weak_map_from_constructor_arguments(&arguments, prototype.borrow().clone())
        }
        NativeFunctionKind::HostConstructor(callback) => {
            let prototype = function
                .properties
                .try_borrow()
                .map_err(|_| JsError::Type("Constructor properties are already borrowed".into()))?
                .get("prototype")
                .cloned();

            let constructed = callback(&arguments)?;
            if let Some(prototype) = prototype {
                object_set_prototype_of(&[constructed.clone(), prototype])?;
            }
            Ok(constructed)
        }
        NativeFunctionKind::BoundFunction {
            target,
            bound_arguments,
            ..
        } => {
            let mut forwarded = bound_arguments.clone();
            forwarded.extend(arguments);
            construct_value(target.clone(), forwarded, runtime, budget)
        }
        NativeFunctionKind::PromiseConstructor => construct_promise(&arguments, runtime, budget),
        _ => Err(JsError::Type(format!(
            "{} is not a constructor",
            function.name
        ))),
    }
}

#[cfg(test)]
mod native_array_result_prototype_tests {
    use super::{Runtime, Value};

    #[test]
    fn native_string_and_regexp_arrays_inherit_array_prototype() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var key = {
                h: "nativeArrayIterator",
                toString: function() { return this.h; }
            };

            Object.defineProperty(Array.prototype, key, {
                value: 41,
                writable: true,
                configurable: true
            });

            var pieces = "left,right".split(",");
            var matches = "right,right".match(/right/g);
            var captures = /(right)/.exec("left,right");

            Object.getPrototypeOf(pieces) === Array.prototype
                && Object.getPrototypeOf(matches) === Array.prototype
                && Object.getPrototypeOf(captures) === Array.prototype
                && (key in pieces)
                && (key in matches)
                && (key in captures)
                && pieces[0] === "left"
                && matches.length === 2
                && captures[0] === "right"
                && captures[1] === "right";
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn number_to_string_split_join_chain_is_callable() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var text = Math.random().toString(36);
            var suffix = text.substring(7);
            var pieces = suffix.split("");

            typeof text.substring === "function"
                && typeof suffix.split === "function"
                && typeof pieces.join === "function"
                && pieces.join("") === suffix
                && "abc".split("").join("") === "abc";
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn function_call_preserves_explicit_null_array_prototype() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            function makeArray() {
                var value = [];
                Object.setPrototypeOf(value, null);
                return value;
            }

            var direct = [];
            Object.setPrototypeOf(direct, null);

            var ordinary = makeArray();
            var called = makeArray.call(null);

            Object.getPrototypeOf(direct) === null
                && Object.getPrototypeOf(ordinary) === null
                && Object.getPrototypeOf(called) === null;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn native_passthrough_array_results_preserve_explicit_prototypes() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var frozen = [];
            Object.setPrototypeOf(frozen, null);
            var freezeResult = Object.freeze(frozen);

            var sorted = [];
            Object.setPrototypeOf(sorted, null);
            var sortResult = Array.prototype.sort.call(sorted);

            var nested = [];
            Object.setPrototypeOf(nested, null);
            var holder = [nested];
            var popped = holder.pop();

            var wrapped = Object(nested);

            Object.getPrototypeOf(freezeResult) === null
                && Object.getPrototypeOf(sortResult) === null
                && Object.getPrototypeOf(popped) === null
                && Object.getPrototypeOf(wrapped) === null;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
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
    fn conditional_operator_selects_the_correct_branch() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("true ? 10 : 20").unwrap(),
            Value::Number(10.0)
        );
        assert_eq!(
            runtime.evaluate("false ? 10 : 20").unwrap(),
            Value::Number(20.0)
        );
    }

    #[test]
    fn conditional_operator_is_right_associative() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("true ? false ? 1 : 2 : 3").unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(
            runtime.evaluate("false ? 1 : true ? 2 : 3").unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn conditional_operator_evaluates_only_the_selected_branch() {
        let mut runtime = Runtime::new();
        runtime.evaluate("let calls = 0;").unwrap();

        assert_eq!(
            runtime
                .evaluate("true ? (calls = calls + 1) : (calls = calls + 10)")
                .unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            runtime
                .evaluate("false ? (calls = calls + 10) : (calls = calls + 1)")
                .unwrap(),
            Value::Number(2.0)
        );
        assert_eq!(runtime.evaluate("calls").unwrap(), Value::Number(2.0));
    }

    #[test]
    fn abstract_equality_handles_null_undefined_and_primitive_coercion() {
        let mut runtime = Runtime::new();

        for (source, expected) in [
            ("undefined == null", true),
            ("null == undefined", true),
            ("null != undefined", false),
            ("0 == '0'", true),
            ("'' == 0", true),
            ("'0x10' == 16", true),
            ("false == 0", true),
            ("true == 1", true),
            ("[] == ''", true),
            ("({}) == '[object Object]'", true),
            ("[] == []", false),
            ("Number.NaN == Number.NaN", false),
            ("'1' != 1", false),
        ] {
            assert_eq!(
                runtime.evaluate(source).unwrap(),
                Value::Boolean(expected),
                "unexpected result for {source}"
            );
        }
    }

    #[test]
    fn strict_equality_does_not_apply_abstract_coercions() {
        let mut runtime = Runtime::new();

        for (source, expected) in [
            ("undefined === null", false),
            ("undefined !== null", true),
            ("0 === '0'", false),
            ("0 !== '0'", true),
            ("false === 0", false),
            ("'same' === 'same'", true),
        ] {
            assert_eq!(
                runtime.evaluate(source).unwrap(),
                Value::Boolean(expected),
                "unexpected result for {source}"
            );
        }
    }

    #[test]
    fn null_undefined_loose_equality_short_circuits_conditional_branch() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("undefined == null ? 17 : undefined.stvsc")
                .unwrap(),
            Value::Number(17.0)
        );
    }

    #[test]
    fn nullish_coalescing_uses_fallback_for_null_and_undefined() {
        let mut runtime = Runtime::new();

        assert_eq!(runtime.evaluate("null ?? 42").unwrap(), Value::Number(42.0));
        assert_eq!(
            runtime.evaluate("undefined ?? 42").unwrap(),
            Value::Number(42.0)
        );
        assert_eq!(
            runtime.evaluate("null ?? undefined ?? 7").unwrap(),
            Value::Number(7.0)
        );
    }

    #[test]
    fn nullish_coalescing_preserves_non_nullish_falsey_values() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("false ?? true").unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(runtime.evaluate("0 ?? 42").unwrap(), Value::Number(0.0));
        assert_eq!(
            runtime.evaluate("'' ?? 'fallback'").unwrap(),
            Value::String(String::new())
        );
    }

    #[test]
    fn nullish_coalescing_short_circuits_the_fallback_expression() {
        let mut runtime = Runtime::new();
        runtime.evaluate("let calls = 0;").unwrap();

        assert_eq!(
            runtime.evaluate("false ?? (calls = calls + 1)").unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(
            runtime.evaluate("0 ?? (calls = calls + 1)").unwrap(),
            Value::Number(0.0)
        );
        assert_eq!(runtime.evaluate("calls").unwrap(), Value::Number(0.0));

        assert_eq!(
            runtime.evaluate("null ?? (calls = calls + 1)").unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(runtime.evaluate("calls").unwrap(), Value::Number(1.0));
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
    fn constructors_initialize_this_and_support_prototypes_and_in() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                function Counter(value) {
                    this.value = value;
                }

                Counter.prototype.kind = "counter";
                let counter = new Counter(42);

                counter.value === 42
                    && counter.kind === "counter"
                    && counter instanceof Counter
                    && ("value" in counter)
                    && ("kind" in counter)
                    && !("missing" in counter)
                    && ("prototype" in Counter);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn instanceof_follows_multiple_prototype_levels() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                function Base() {
                    this.base = true;
                }
                function Child() {
                    this.child = true;
                }

                Child.prototype = new Base();
                let value = new Child();

                value instanceof Child
                    && value instanceof Base
                    && value.base === true
                    && value.child === true
                    && ("base" in value);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_object_return_replaces_the_created_instance() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                function Replaced() {
                    this.value = 1;
                    return { value: 2 };
                }

                let value = new Replaced();
                value.value === 2 && !(value instanceof Replaced);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn in_operator_rejects_primitive_right_operands() {
        let mut runtime = Runtime::new();

        let result = runtime.evaluate("'value' in 42");
        assert!(matches!(result, Err(JsError::Type(_))));
    }

    #[test]
    fn c_style_for_loop_runs_initializer_condition_and_postfix_update() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                let total = 0;
                for (let i = 0; i < 5; i++) {
                    total = total + i;
                }
                total;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Number(10.0));
    }

    #[test]
    fn for_loop_supports_prefix_update_and_missing_clauses() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                let i = 2;
                let old = i++;
                let current = ++i;

                let total = 0;
                for (; i < 5; ++i) {
                    total = total + i;
                }

                old === 2 && current === 4 && total === 4 && i === 5;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn for_loop_let_binding_does_not_escape_its_scope() {
        let mut runtime = Runtime::new();

        let result = runtime.evaluate("for (let i = 0; i < 2; i++) { } i;");
        assert!(matches!(result, Err(JsError::Reference(_))));
    }

    #[test]
    fn return_propagates_out_of_a_for_loop() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                function findValue() {
                    for (let i = 0; i < 10; i++) {
                        if (i === 4) {
                            return i;
                        }
                    }
                    return -1;
                }
                findValue();
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Number(4.0));
    }

    #[test]
    fn native_constructors_require_new_and_return_constructed_objects() {
        let mut runtime = Runtime::new();

        runtime
            .register_native_constructor("Box", |arguments| Value::array(arguments.to_vec()))
            .unwrap();

        let result = runtime
            .evaluate("let boxValue = new Box(7, 9); boxValue.length;")
            .unwrap();
        assert_eq!(result, Value::Number(2.0));

        let first = runtime.evaluate("boxValue[0];").unwrap();
        assert_eq!(first, Value::Number(7.0));

        assert!(matches!(runtime.evaluate("Box();"), Err(JsError::Type(_))));
    }

    #[test]
    fn registered_native_constructor_exposes_prototype_and_instanceof() {
        let mut runtime = Runtime::new();

        runtime
            .register_native_constructor("Box", |arguments| Value::array(arguments.to_vec()))
            .unwrap();

        let result = runtime
            .evaluate(
                r#"
                Box.prototype.kind = "box";
                let boxValue = new Box(7, 9);

                boxValue instanceof Box
                    && Box.prototype.isPrototypeOf(boxValue)
                    && Box.prototype.constructor === Box
                    && boxValue.kind === "box"
                    && boxValue.length === 2
                    && Object.keys(Box).indexOf("prototype") === -1
                    && Object.getOwnPropertyNames(Box).indexOf("prototype") !== -1;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn ordinary_native_functions_cannot_be_used_as_constructors() {
        let mut runtime = Runtime::new();

        runtime
            .register_native_function("Plain", |_| Ok(Value::Number(1.0)))
            .unwrap();

        assert!(matches!(
            runtime.evaluate("new Plain();"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn function_arguments_are_indexed_mutable_and_have_length() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                function inspect(first, second) {
                    let original = arguments[0];
                    arguments[0] = first + second;

                    return arguments.length === 3
                        && original === first
                        && arguments[0] === 9
                        && arguments[2] === 7;
                }

                inspect(4, 5, 7);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn formal_arguments_parameter_shadows_implicit_arguments_array() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                function useArguments(arguments) {
                    return arguments + 1;
                }

                useArguments(41);
                "#,
            )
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
    fn optional_chaining_short_circuits_member_chains() {
        let mut runtime = Runtime::new();

        runtime.evaluate("let empty = null;").unwrap();

        assert_eq!(
            runtime.evaluate("empty?.profile.name").unwrap(),
            Value::Undefined
        );

        runtime
            .evaluate("let user = { profile: { name: 'Katz' } };")
            .unwrap();

        assert_eq!(
            runtime.evaluate("user?.profile.name").unwrap(),
            Value::String("Katz".into())
        );

        assert_eq!(
            runtime.evaluate("empty?.profile.getName()").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn optional_computed_access_skips_key_evaluation_when_nullish() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate("let empty = null; let calls = 0;")
            .unwrap();

        assert_eq!(
            runtime.evaluate("empty?.[calls = calls + 1]").unwrap(),
            Value::Undefined
        );
        assert_eq!(runtime.evaluate("calls").unwrap(), Value::Number(0.0));

        runtime
            .evaluate("let item = { name: 'Katz' }; let key = 'name';")
            .unwrap();

        assert_eq!(
            runtime.evaluate("item?.[key]").unwrap(),
            Value::String("Katz".into())
        );
    }

    #[test]
    fn optional_calls_skip_arguments_and_call_present_functions() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate("let absent = null; let calls = 0;")
            .unwrap();

        assert_eq!(
            runtime.evaluate("absent?.(calls = calls + 1)").unwrap(),
            Value::Undefined
        );
        assert_eq!(runtime.evaluate("calls").unwrap(), Value::Number(0.0));

        runtime
            .evaluate("let callback = value => value + 1;")
            .unwrap();

        assert_eq!(
            runtime.evaluate("callback?.(41)").unwrap(),
            Value::Number(42.0)
        );

        runtime
            .evaluate("let holder = { callback: null };")
            .unwrap();

        assert_eq!(
            runtime.evaluate("holder.callback?.()").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn optional_chaining_preserves_parenthesized_chain_boundaries() {
        let mut runtime = Runtime::new();

        runtime.evaluate("let empty = null;").unwrap();

        assert_eq!(
            runtime.evaluate("empty?.profile.name").unwrap(),
            Value::Undefined
        );

        assert!(matches!(
            runtime.evaluate("(empty?.profile).name"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn optional_chains_are_not_assignment_targets() {
        let mut runtime = Runtime::new();

        runtime.evaluate("let object = null;").unwrap();

        assert!(matches!(
            runtime.evaluate("object?.value = 1"),
            Err(JsError::Syntax(_))
        ));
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
    fn array_filter_selects_values_and_passes_callback_arguments_and_this_arg() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [1, 2, 3, 4];
                let receiver = { minimum: 3 };
                let indexes = "";

                let filtered = values.filter(function(value, index, array) {
                    indexes += index;
                    return array === values && value >= this.minimum;
                }, receiver);

                let generic = Array.prototype.filter.call(
                    [0, 1, 2, 3],
                    function(value) { return value % 2 === 0; }
                );

                filtered.length === 2 &&
                    filtered[0] === 3 &&
                    filtered[1] === 4 &&
                    indexes === "0123" &&
                    values.length === 4 &&
                    generic.length === 2 &&
                    generic[0] === 0 &&
                    generic[1] === 2 &&
                    Array.prototype.filter.length === 1 &&
                    Object.keys(Array.prototype).indexOf("filter") === -1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_filter_skips_holes_and_uses_initial_length() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [1, 2, 3];
                delete values[1];

                let filtered = values.filter(function(value, index) {
                    if (index === 0) {
                        values[2] = 30;
                        values.push(4);
                    }
                    return true;
                });

                filtered.length === 2 &&
                    filtered[0] === 1 &&
                    filtered[1] === 30 &&
                    values.length === 4 &&
                    ("1" in filtered);
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_map_transforms_values_and_passes_callback_arguments_and_this_arg() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [2, 3, 4];
                let receiver = { factor: 10 };
                let indexes = "";

                let mapped = values.map(function(value, index, array) {
                    indexes += index;
                    if (array !== values) return -1;
                    return value * this.factor + index;
                }, receiver);

                let generic = Array.prototype.map.call(
                    [1, 2],
                    function(value) { return value + this.offset; },
                    { offset: 5 }
                );

                mapped.length === 3 &&
                    mapped[0] === 20 &&
                    mapped[1] === 31 &&
                    mapped[2] === 42 &&
                    values[0] === 2 &&
                    indexes === "012" &&
                    generic[0] === 6 &&
                    generic[1] === 7 &&
                    Array.prototype.map.length === 1 &&
                    Object.keys(Array.prototype).indexOf("map") === -1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_map_preserves_holes_and_uses_initial_length() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [1, 2, 3];
                delete values[1];

                let mapped = values.map(function(value, index) {
                    if (index === 0) {
                        values[2] = 30;
                        values.push(4);
                    }
                    return value * 10;
                });

                mapped.length === 3 &&
                    mapped[0] === 10 &&
                    !("1" in mapped) &&
                    mapped[1] === undefined &&
                    mapped[2] === 300 &&
                    values.length === 4 &&
                    mapped !== values;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_for_each_passes_callback_arguments_and_this_arg() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [2, 3, 4];
                let receiver = { factor: 10, total: 0 };
                let indexes = "";

                let returned = values.forEach(function(value, index, array) {
                    this.total += value * this.factor;
                    indexes += index;
                    if (array !== values) this.total = -100;
                }, receiver);

                let generic_result = Array.prototype.forEach.call(
                    values,
                    function(value) { this.total += value; },
                    receiver
                );

                returned === undefined
                    && generic_result === undefined
                    && receiver.total === 99
                    && indexes === "012"
                    && Array.prototype.forEach.length === 1
                    && Object.keys(Array.prototype).indexOf("forEach") === -1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_for_each_skips_holes_and_uses_initial_length() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [1, 2, 3];
                delete values[1];

                let seen = [];
                values.forEach(function(value, index) {
                    seen.push(index + ":" + value);

                    if (index === 0) {
                        values[2] = 30;
                        values.push(4);
                    }
                });

                seen.length === 2
                    && seen[0] === "0:1"
                    && seen[1] === "2:30"
                    && values.length === 4;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_callback_methods_reject_non_callable_arguments() {
        let mut runtime = Runtime::new();

        assert!(runtime.evaluate("[1, 2].some(3);").is_err());
        assert!(runtime.evaluate("[1, 2].find();").is_err());
        assert!(runtime.evaluate("[1, 2].forEach(3);").is_err());
        assert!(runtime.evaluate("[1, 2].map(3);").is_err());
        assert!(runtime.evaluate("[1, 2].filter(3);").is_err());
        assert!(
            runtime
                .evaluate("Array.prototype.forEach.call([], 3);")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("Array.prototype.map.call([], 3);")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("Array.prototype.filter.call([], 3);")
                .is_err()
        );
    }

    #[test]
    fn string_replace_supports_literal_search_and_replacement_tokens() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var first = "cat cat".replace("cat", "dog");
                var second = "abc".replace(/(b)/, "<$1:$&:$$:$`:$'>");
                first === "dog cat" && second === "a<b:b:$:a:c>c";
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn string_replace_supports_global_regexp_and_callback_replacers() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var result = "a1b2".replace(
                    /([0-9])/g,
                    function(match, digit, offset, input) {
                        return digit + offset;
                    }
                );
                result === "a11b23";
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn string_replace_with_regexp_preserves_non_global_single_match_behavior() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(r#""a1b2".replace(/([0-9])/, "[$1]") === "a[1]b2";"#)
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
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

    #[test]
    fn regex_literals_support_test_and_capture_exec() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"var re = /ab+(c)/i;
               re.test("xxABBC") &&
               re.ignoreCase === true &&
               re.exec("xxABBC")[0] === "ABBC" &&
               re.exec("xxABBC")[1] === "C";"#,
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn regexp_constructor_supports_test_and_exec() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"var re = new RegExp("a(b+)", "i");
               re.test("ABB") &&
               re.exec("xABB")[0] === "ABB" &&
               re.exec("xABB")[1] === "BB" &&
               re.exec("missing") === null;"#,
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn global_regexp_exec_advances_last_index_and_resets_after_failure() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"
                var re = /a(.)/g;
                var first = re.exec("ba1a2");
                var first_ok = first[0] === "a1" &&
                    first[1] === "1" &&
                    first.index === 1 &&
                    re.lastIndex === 3;

                var second = re.exec("ba1a2");
                var second_ok = second[0] === "a2" &&
                    second[1] === "2" &&
                    second.index === 3 &&
                    re.lastIndex === 5;

                var failed = re.exec("ba1a2") === null &&
                    re.lastIndex === 0;

                re.global === true && first_ok && second_ok && failed;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn global_regexp_test_shares_and_obeys_last_index() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"
                var re = /a/g;
                var first = re.test("ba") && re.lastIndex === 2;
                var second = !re.test("ba") && re.lastIndex === 0;

                re.lastIndex = 1;
                var third = re.exec("ba");
                first && second &&
                    third[0] === "a" &&
                    third.index === 1 &&
                    re.lastIndex === 2;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn non_global_regexp_does_not_change_last_index() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"
                var re = /a/;
                re.lastIndex = 1;
                var matched = re.exec("ba");
                matched[0] === "a" &&
                    matched.index === 1 &&
                    re.lastIndex === 1 &&
                    re.test("ba") &&
                    re.lastIndex === 1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn regexp_rejects_duplicate_and_unsupported_flags() {
        let mut runtime = Runtime::new();
        assert!(runtime.evaluate(r#"new RegExp("x", "ii");"#).is_err());
        assert!(runtime.evaluate(r#"new RegExp("x", "z");"#).is_err());
    }

    #[test]
    fn bitwise_operators_follow_javascript_precedence_and_int32_rules() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                "(5 & 3) === 1 && (5 | 2) === 7 && (5 ^ 1) === 4 && \
             (~0) === -1 && (-1 >>> 1) === 2147483647 && \
             (8 >> 2) === 2 && (1 << 3) === 8 && (1 | (2 & 4)) === 1;",
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn regex_literals_and_division_are_distinguished() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"var ratio = 12 / 3;
               var re = /^ab[c]/i;
               ratio === 4 && re.test("ABc");"#,
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn single_source_limit_matches_two_mebibytes() {
        let mut runtime = Runtime::new();
        let accepted = format!("/*{}*/ 7;", "x".repeat(crate::MAX_SOURCE_SIZE - 16));
        assert_eq!(runtime.evaluate(&accepted).unwrap(), Value::Number(7.0));

        let rejected = format!("/*{}*/ 7;", "x".repeat(crate::MAX_SOURCE_SIZE + 1));
        assert!(matches!(
            runtime.evaluate(&rejected),
            Err(JsError::LimitExceeded("source size"))
        ));
    }
}

#[cfg(test)]
mod builtin_global_binding_tests {
    use super::*;

    #[test]
    fn engine_builtins_do_not_consume_user_binding_quota() {
        let mut runtime = Runtime::new().with_binding_limit(2);

        assert!(runtime.get_global("RegExp").is_some());
        assert_eq!(
            runtime.get_global("Infinity"),
            Some(Value::Number(f64::INFINITY))
        );
        assert!(
            runtime
                .get_global("NaN")
                .is_some_and(|value| matches!(value, Value::Number(number) if number.is_nan()))
        );

        runtime.evaluate("let first = 1; let second = 2;").unwrap();

        assert_eq!(
            runtime.evaluate("first + second").unwrap(),
            Value::Number(3.0)
        );

        assert!(matches!(
            runtime.evaluate("let third = 3;"),
            Err(JsError::LimitExceeded("bindings per scope"))
        ));
    }

    #[test]
    fn script_global_can_shadow_engine_builtin() {
        let mut runtime = Runtime::new();

        runtime.evaluate("let RegExp = 7;").unwrap();

        assert_eq!(runtime.evaluate("RegExp").unwrap(), Value::Number(7.0));
        assert_eq!(runtime.get_global("RegExp"), Some(Value::Number(7.0)));
    }

    #[test]
    fn numeric_constants_are_available_as_global_builtins() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    "Infinity > Number.MAX_VALUE && \
                 -Infinity < -Number.MAX_VALUE && \
                 isFinite(Infinity) === false && \
                 isNaN(NaN) && \
                 Number.isNaN(NaN) && \
                 Number.isNaN(0 / 0)"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn script_globals_can_shadow_numeric_engine_builtins() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let Infinity = 42; let NaN = 7; Infinity + NaN;")
                .unwrap(),
            Value::Number(49.0)
        );
    }

    #[test]
    fn host_registration_cannot_replace_engine_builtin() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.register_native_function("RegExp", |_| Ok(Value::Undefined)),
            Err(JsError::Syntax(_))
        ));
    }
}

#[cfg(test)]
mod for_in_and_typeof_tests {
    use super::*;

    #[test]
    fn for_in_iterates_plain_object_keys() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"var object = {alpha: 1, beta: 2};
                       var result = "";
                       for (var key in object) { result = result + key; }
                       result"#,
                )
                .unwrap(),
            Value::String("alphabeta".into())
        );
    }

    #[test]
    fn for_in_supports_an_existing_variable_target() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"var key;
                       var object = {first: 1, second: 2};
                       var result = "";
                       for (key in object) { result = result + key; }
                       result"#,
                )
                .unwrap(),
            Value::String("firstsecond".into())
        );
    }

    #[test]
    fn for_in_iterates_array_indices() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"var values = [10, 20, 30];
                       var result = "";
                       for (var index in values) { result = result + index; }
                       result"#,
                )
                .unwrap(),
            Value::String("012".into())
        );
    }

    #[test]
    fn lexical_for_in_binding_does_not_escape_loop_scope() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("for (let key in {alpha: 1}) { key; } typeof key",)
                .unwrap(),
            Value::String("undefined".into())
        );
    }

    #[test]
    fn for_in_supports_const_declarations() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"var result = "";
                       for (const key in {alpha: 1, beta: 2}) {
                           result = result + key;
                       }
                       result"#,
                )
                .unwrap(),
            Value::String("alphabeta".into())
        );
    }

    #[test]
    fn typeof_handles_undeclared_names_without_throwing() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("typeof neverDeclared").unwrap(),
            Value::String("undefined".into())
        );
        assert_eq!(
            runtime.evaluate("typeof (alsoNeverDeclared)").unwrap(),
            Value::String("undefined".into())
        );
    }

    #[test]
    fn typeof_reports_primitive_and_object_types() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"[
                    typeof undefined,
                    typeof null,
                    typeof true,
                    typeof 42,
                    typeof "text",
                    typeof function() {},
                    typeof {},
                    typeof []
                ]"#,
            )
            .unwrap();

        let Value::Array(array) = result else {
            panic!("Expected an array of typeof results");
        };

        assert_eq!(
            array.elements.borrow().clone(),
            vec![
                Value::String("undefined".into()),
                Value::String("object".into()),
                Value::String("boolean".into()),
                Value::String("number".into()),
                Value::String("string".into()),
                Value::String("function".into()),
                Value::String("object".into()),
                Value::String("object".into()),
            ]
        );
    }

    #[test]
    fn typeof_does_not_suppress_uninitialized_binding_errors() {
        let mut runtime = Runtime::new();

        runtime.declare("later", Value::Undefined, true).unwrap();

        runtime
            .globals
            .get("later")
            .expect("binding was declared")
            .borrow_mut()
            .initialized = false;

        assert!(matches!(
            runtime.evaluate("typeof later"),
            Err(JsError::Reference(_))
        ));
    }
}

#[cfg(test)]
mod global_object_binding_tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    #[derive(Debug, Default)]
    struct TestGlobalObject {
        properties: RefCell<HashMap<String, Value>>,
    }

    impl HostObject for TestGlobalObject {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn get(&self, property: &str) -> Result<Value, JsError> {
            Ok(self
                .properties
                .borrow()
                .get(property)
                .cloned()
                .unwrap_or(Value::Undefined))
        }

        fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
            self.properties
                .borrow_mut()
                .insert(property.to_owned(), value);
            Ok(())
        }

        fn has_property(&self, property: &str) -> Result<bool, JsError> {
            Ok(self.properties.borrow().contains_key(property))
        }
    }

    fn runtime_with_global_object() -> (Runtime, Rc<TestGlobalObject>) {
        let global = Rc::new(TestGlobalObject::default());
        let host: Rc<dyn HostObject> = global.clone();

        let mut runtime = Runtime::new();
        runtime.register_global_object(host.clone()).unwrap();
        runtime.register_host_object("window", host).unwrap();

        (runtime, global)
    }

    #[test]
    fn top_level_this_is_the_registered_global_object() {
        let (mut runtime, global) = runtime_with_global_object();

        assert_eq!(
            runtime.evaluate("this === window").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            runtime.evaluate("typeof this").unwrap(),
            Value::String("object".into())
        );

        runtime.evaluate("this.answer = 42;").unwrap();
        assert_eq!(global.get("answer").unwrap(), Value::Number(42.0));
    }

    #[test]
    fn function_receiver_this_overrides_top_level_script_this() {
        let (mut runtime, _) = runtime_with_global_object();

        assert_eq!(
            runtime.evaluate(
                "var receiver = { value: 7, read: function() { return this.value; } };                  receiver.read()"
            ).unwrap(),
            Value::Number(7.0)
        );
    }

    #[test]
    fn script_this_is_restored_after_evaluation() {
        let (mut runtime, _) = runtime_with_global_object();

        assert_eq!(
            runtime.evaluate("this === window").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            runtime.evaluate("this === window").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn computed_method_call_preserves_receiver() {
        let (mut runtime, _) = runtime_with_global_object();

        runtime
            .evaluate("var receiver = { value: 9, read: function() { return this.value; } };")
            .unwrap();

        assert_eq!(
            runtime.evaluate("receiver['read']()").unwrap(),
            Value::Number(9.0)
        );
    }

    #[test]
    fn top_level_this_without_host_global_is_undefined() {
        let mut runtime = Runtime::new();

        assert_eq!(runtime.evaluate("this").unwrap(), Value::Undefined);
    }

    #[test]
    fn top_level_var_and_window_property_share_one_value() {
        let (mut runtime, global) = runtime_with_global_object();

        runtime.evaluate("var shared = 1;").unwrap();
        assert_eq!(
            runtime.evaluate("window.shared").unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(global.get("shared").unwrap(), Value::Number(1.0));

        runtime.evaluate("window.shared = 2;").unwrap();
        assert_eq!(runtime.evaluate("shared").unwrap(), Value::Number(2.0));

        runtime.evaluate("shared = 3;").unwrap();
        assert_eq!(
            runtime.evaluate("window.shared").unwrap(),
            Value::Number(3.0)
        );
        assert_eq!(global.get("shared").unwrap(), Value::Number(3.0));
    }

    #[test]
    fn window_properties_are_resolvable_as_bare_identifiers() {
        let (mut runtime, global) = runtime_with_global_object();

        runtime.evaluate("window.externalName = 7;").unwrap();
        assert_eq!(
            runtime.evaluate("externalName + 1").unwrap(),
            Value::Number(8.0)
        );

        runtime.evaluate("externalName = 9;").unwrap();
        assert_eq!(
            runtime.evaluate("window.externalName").unwrap(),
            Value::Number(9.0)
        );
        assert_eq!(global.get("externalName").unwrap(), Value::Number(9.0));
    }

    #[test]
    fn top_level_let_remains_lexical_and_shadows_window_property() {
        let (mut runtime, _) = runtime_with_global_object();

        runtime
            .evaluate("window.shadowed = 1; let shadowed = 2;")
            .unwrap();

        assert_eq!(runtime.evaluate("shadowed").unwrap(), Value::Number(2.0));
        assert_eq!(
            runtime.evaluate("window.shadowed").unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            runtime.evaluate("window.lexicalOnly").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn top_level_function_declarations_are_exposed_on_window() {
        let (mut runtime, _) = runtime_with_global_object();

        runtime
            .evaluate("function addOne(value) { return value + 1; }")
            .unwrap();

        assert_eq!(runtime.evaluate("addOne(2)").unwrap(), Value::Number(3.0));
        assert_eq!(
            runtime.evaluate("window.addOne(4)").unwrap(),
            Value::Number(5.0)
        );
    }

    #[test]
    fn typeof_recognizes_window_properties_even_when_undefined() {
        let (mut runtime, _) = runtime_with_global_object();

        runtime
            .evaluate("window.presentButUndefined = undefined;")
            .unwrap();

        assert_eq!(
            runtime.evaluate("typeof presentButUndefined").unwrap(),
            Value::String("undefined".into())
        );
        assert_eq!(
            runtime.evaluate("typeof neverDeclared").unwrap(),
            Value::String("undefined".into())
        );
    }

    #[test]
    fn var_without_initializer_preserves_existing_window_property() {
        let (mut runtime, _) = runtime_with_global_object();

        runtime
            .evaluate("window.preexisting = 42; var preexisting;")
            .unwrap();

        assert_eq!(
            runtime.evaluate("preexisting").unwrap(),
            Value::Number(42.0)
        );
        assert_eq!(
            runtime.evaluate("window.preexisting").unwrap(),
            Value::Number(42.0)
        );
    }
}

#[cfg(test)]
mod date_builtin_tests {
    use super::{Runtime, Value};

    #[test]
    fn date_constructor_supports_epoch_and_millisecond_methods() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("new Date(0).getTime()").unwrap(),
            Value::Number(0.0)
        );
        assert_eq!(
            runtime.evaluate("new Date(1234).valueOf()").unwrap(),
            Value::Number(1234.0)
        );
        assert_eq!(
            runtime.evaluate("new Date(0).toISOString()").unwrap(),
            Value::String("1970-01-01T00:00:00.000Z".into())
        );
    }

    #[test]
    fn date_now_returns_a_finite_epoch_timestamp() {
        let mut runtime = Runtime::new();

        let before = super::current_time_millis();
        let value = runtime.evaluate("Date.now()").unwrap();
        let after = super::current_time_millis();

        let Value::Number(timestamp) = value else {
            panic!("Date.now() did not return a number");
        };

        assert!(timestamp.is_finite());
        assert!(timestamp >= before as f64);
        assert!(timestamp <= after as f64);
    }

    #[test]
    fn date_without_arguments_uses_the_current_clock() {
        let mut runtime = Runtime::new();

        let before = super::current_time_millis();
        let value = runtime.evaluate("new Date().getTime()").unwrap();
        let after = super::current_time_millis();

        let Value::Number(timestamp) = value else {
            panic!("Date.getTime() did not return a number");
        };

        assert!(timestamp >= before as f64);
        assert!(timestamp <= after as f64);
    }

    #[test]
    fn date_time_clip_returns_nan_for_invalid_timestamps() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate("new Date(8640000000000001).getTime()")
            .unwrap();

        assert!(matches!(value, Value::Number(number) if number.is_nan()));

        let value = runtime.evaluate("new Date(undefined).getTime()").unwrap();
        assert!(matches!(value, Value::Number(number) if number.is_nan()));
    }

    #[test]
    fn invalid_date_iso_conversion_throws() {
        let mut runtime = Runtime::new();

        assert!(
            runtime
                .evaluate("new Date(undefined).toISOString()")
                .is_err()
        );
    }

    #[test]
    fn date_static_now_is_an_existing_constructor_property() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("'now' in Date").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn date_supports_negative_timestamps_in_iso_output() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("new Date(-1).toISOString()").unwrap(),
            Value::String("1969-12-31T23:59:59.999Z".into())
        );
    }
}

#[cfg(test)]
mod error_constructor_subclass_tests {
    use super::{Runtime, Value};

    #[test]
    fn standard_error_subclasses_have_correct_prototype_chains() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var evalError = new EvalError("eval");
            var rangeError = new RangeError("range");
            var referenceError = new ReferenceError("reference");
            var syntaxError = new SyntaxError("syntax");
            var typeError = new TypeError("type");
            var uriError = new URIError("uri");

            evalError.name === "EvalError"
                && evalError.message === "eval"
                && evalError instanceof EvalError
                && evalError instanceof Error
                && rangeError.name === "RangeError"
                && rangeError instanceof RangeError
                && rangeError instanceof Error
                && referenceError.name === "ReferenceError"
                && referenceError instanceof ReferenceError
                && referenceError instanceof Error
                && syntaxError.name === "SyntaxError"
                && syntaxError instanceof SyntaxError
                && syntaxError instanceof Error
                && typeError.name === "TypeError"
                && typeError.message === "type"
                && typeError instanceof TypeError
                && typeError instanceof Error
                && uriError.name === "URIError"
                && uriError instanceof URIError
                && uriError instanceof Error;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn error_subclasses_are_callable_and_expose_constructor_metadata() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var error = TypeError("called without new");

            error.name === "TypeError"
                && error.message === "called without new"
                && error instanceof TypeError
                && TypeError.length === 1
                && TypeError.prototype.constructor === TypeError
                && Object.getPrototypeOf(TypeError.prototype) === Error.prototype
                && typeof EvalError === "function"
                && typeof RangeError === "function"
                && typeof ReferenceError === "function"
                && typeof SyntaxError === "function"
                && typeof URIError === "function";
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }
}

#[cfg(test)]
mod exception_flow_tests {

    use super::{JsError, Runtime, Value};

    #[test]
    fn catch_preserves_explicitly_thrown_primitive_values() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "let caught = 0; try { throw 42; } catch (error) { caught = error; } caught"
                )
                .unwrap(),
            Value::Number(42.0)
        );
    }

    #[test]
    fn catch_preserves_thrown_object_identity() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let original = { value: 7 }; let same = false;                  try { throw original; } catch (error) { same = error === original; } same"
            ).unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn runtime_reference_errors_are_catchable_error_objects() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate("try { missingExceptionTestName; } catch (error) { error.name; }")
                .unwrap(),
            Value::String("ReferenceError".into())
        );
    }

    #[test]
    fn runtime_type_errors_are_catchable_error_objects() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate("try { null.value; } catch (error) { error.name; }")
                .unwrap(),
            Value::String("TypeError".into())
        );
    }

    #[test]
    fn catch_binding_is_scoped_and_can_be_omitted() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate("try { throw 9; } catch { 1; } typeof caughtOutside")
                .unwrap(),
            Value::String("undefined".into())
        );
        assert_eq!(
            runtime
                .evaluate("try { throw 9; } catch (caughtOutside) { caughtOutside; }")
                .unwrap(),
            Value::Number(9.0)
        );
        assert_eq!(
            runtime.evaluate("typeof caughtOutside").unwrap(),
            Value::String("undefined".into())
        );
    }

    #[test]
    fn finally_runs_after_return_and_preserves_the_return_value() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let cleanupCount = 0;                  function returnThroughFinally() {                      try { return 7; } finally { cleanupCount = cleanupCount + 1; }                  }                  returnThroughFinally() + cleanupCount"
            ).unwrap(),
            Value::Number(8.0)
        );
    }

    #[test]
    fn return_from_finally_overrides_pending_return() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "function overrideReturn() {                      try { return 1; } finally { return 2; }                  } overrideReturn()"
            ).unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn throw_from_finally_overrides_pending_throw() {
        let mut runtime = Runtime::new();
        assert!(matches!(
            runtime.evaluate("try { throw 'before'; } finally { throw 'after'; }"),
            Err(JsError::Thrown(Value::String(message))) if message == "after"
        ));
    }

    #[test]
    fn finally_runs_before_an_uncaught_throw_is_returned() {
        let mut runtime = Runtime::new();
        assert!(matches!(
            runtime.evaluate(
                "let cleanupAfterThrow = 0;                  try { throw 'uncaught'; } finally { cleanupAfterThrow = 5; }"
            ),
            Err(JsError::Thrown(Value::String(message))) if message == "uncaught"
        ));
        assert_eq!(
            runtime.evaluate("cleanupAfterThrow").unwrap(),
            Value::Number(5.0)
        );
    }

    #[test]
    fn finally_runs_after_a_caught_exception() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let finallyCount = 0;                  try { throw 3; } catch (error) { finallyCount = error; }                  finally { finallyCount = finallyCount + 2; } finallyCount"
            ).unwrap(),
            Value::Number(5.0)
        );
    }

    #[test]
    fn error_constructor_creates_catchable_error_values() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "try { throw new Error('broken'); }                  catch (error) { error.name + ':' + error.message; }"
            ).unwrap(),
            Value::String("Error:broken".into())
        );
    }

    #[test]
    fn error_constructor_exposes_prototype_and_instances_inherit_it() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("Error.prototype.name").unwrap(),
            Value::String("Error".into())
        );
        assert_eq!(
            runtime.evaluate("Error.prototype.message").unwrap(),
            Value::String(String::new())
        );
        assert_eq!(
            runtime
                .evaluate(
                    "Error.prototype.katzMarker = 'inherited'; new Error('broken').katzMarker"
                )
                .unwrap(),
            Value::String("inherited".into())
        );
    }

    #[test]
    fn unhandled_throw_is_returned_to_the_embedding_application() {
        let mut runtime = Runtime::new();
        assert!(matches!(
            runtime.evaluate("throw 23;"),
            Err(JsError::Thrown(Value::Number(value))) if value == 23.0
        ));
    }

    #[test]
    fn try_requires_a_catch_or_finally_clause() {
        let mut runtime = Runtime::new();
        assert!(matches!(
            runtime.evaluate("try {}"),
            Err(JsError::Syntax(_))
        ));
    }

    #[test]
    fn execution_limit_errors_cannot_be_caught() {
        let mut runtime = Runtime::new().with_instruction_limit(32);
        assert!(matches!(
            runtime.evaluate("try { while (true) {} } catch (error) { 1; }"),
            Err(JsError::LimitExceeded("instruction count"))
        ));
    }
}

#[cfg(test)]
mod delete_operator_tests {
    use super::{HostObject, JsError, Runtime, Value};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    #[test]
    fn delete_removes_an_own_object_property() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "let item = { value: 3 };                  delete item.value; 'value' in item"
                )
                .unwrap(),
            Value::Boolean(false)
        );
    }

    #[test]
    fn delete_does_not_remove_an_inherited_property() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "function Parent() {} Parent.prototype.value = 4; \
                 let child = new Parent(); delete child.value; \
                 child.value === 4 && 'value' in child"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn delete_array_index_creates_a_sparse_hole() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let values = [10, 20];                  delete values[0] && values.length === 2 &&                  !('0' in values) && typeof values[0] === 'undefined'"
            ).unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn for_in_skips_deleted_array_indices() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let values = [10, 20, 30]; delete values[1];                  let keys = '';                  for (var key in values) { keys = keys + key; } keys"
            ).unwrap(),
            Value::String("02".into())
        );
    }

    #[test]
    fn assigning_to_a_deleted_array_index_fills_the_hole() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let values = [10, 20]; delete values[0];                  values[0] = 7; '0' in values && values[0] === 7"
            ).unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn delete_does_not_remove_array_length() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let values = [1, 2];                  !delete values.length && values.length === 2"
            ).unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn delete_handles_missing_and_lexical_identifiers() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let protectedValue = 1;                  delete protectedValue === false && delete absentValue === true"
            ).unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn array_builtin_exposes_a_deletable_entries_property() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "'entries' in Array.prototype &&                  delete Array.prototype.entries &&                  !('entries' in Array.prototype)"
            ).unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn array_constructor_supports_length_and_values() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let sparse = Array(3); let full = Array(4, 5);                  sparse.length === 3 && !('0' in sparse) &&                  full.length === 2 && full[0] === 4 && full[1] === 5"
            ).unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn array_is_array_identifies_only_array_values() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    r#"
                Array.isArray([]) &&
                Array.isArray(Array(3)) &&
                Array.isArray(new Array()) &&
                !Array.isArray({}) &&
                !Array.isArray({ length: 0 }) &&
                !Array.isArray(null) &&
                !Array.isArray("array") &&
                Array.isArray.call(null, [1, 2])
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[derive(Debug, Default)]
    struct MutableGlobal {
        properties: RefCell<HashMap<String, Value>>,
    }

    impl HostObject for MutableGlobal {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn get(&self, property: &str) -> Result<Value, JsError> {
            Ok(self
                .properties
                .borrow()
                .get(property)
                .cloned()
                .unwrap_or(Value::Undefined))
        }

        fn set(&self, property: &str, value: Value) -> Result<(), JsError> {
            self.properties
                .borrow_mut()
                .insert(property.to_owned(), value);
            Ok(())
        }

        fn delete(&self, property: &str) -> Result<bool, JsError> {
            self.properties.borrow_mut().remove(property);
            Ok(true)
        }

        fn has_property(&self, property: &str) -> Result<bool, JsError> {
            Ok(self.properties.borrow().contains_key(property))
        }
    }

    #[test]
    fn delete_removes_an_expando_from_the_global_object() {
        let mut runtime = Runtime::new();
        let global = Rc::new(MutableGlobal::default());
        global
            .properties
            .borrow_mut()
            .insert("expando".into(), Value::Number(9.0));

        let host: Rc<dyn HostObject> = global;
        runtime.register_global_object(host.clone()).unwrap();
        runtime.register_host_object("window", host).unwrap();

        assert_eq!(
            runtime
                .evaluate("delete window.expando; typeof expando")
                .unwrap(),
            Value::String("undefined".into())
        );
    }
}

#[cfg(test)]
mod compound_assignment_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn plus_assign_adds_numbers_and_strings() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let count = 4; count += 3; count")
                .unwrap(),
            Value::Number(7.0)
        );
        assert_eq!(
            runtime
                .evaluate("let message = 'hello'; message += ' world'; message")
                .unwrap(),
            Value::String("hello world".into())
        );
    }

    #[test]
    fn plus_assign_updates_object_and_computed_properties() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let item = { value: 5 }; item.value += 2; item['value']")
                .unwrap(),
            Value::Number(7.0)
        );
    }

    #[test]
    fn plus_assign_evaluates_target_and_rhs_once() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate(
                "let lookups = 0; let holder = { value: 3 };                  function getHolder() {                      lookups = lookups + 1; return holder;                  }                  getHolder().value += (lookups = lookups + 2);                  lookups * 10 + holder.value"
            ).unwrap(),
            Value::Number(36.0)
        );
    }

    #[test]
    fn plus_assign_is_right_associative() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let a = 1; let b = 2; a += b += 3; a * 10 + b")
                .unwrap(),
            Value::Number(65.0)
        );
    }

    #[test]
    fn plus_assign_rejects_invalid_targets() {
        let mut runtime = Runtime::new();
        assert!(matches!(
            runtime.evaluate("1 += 2"),
            Err(JsError::Syntax(_))
        ));
    }
}

#[cfg(test)]
mod arguments_array_prototype_tests {
    use super::{Runtime, Value};

    #[test]
    fn arguments_and_sliced_arguments_inherit_array_prototype() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var key = {
                h: "sharedIterator",
                toString: function() { return this.h; }
            };

            Object.defineProperty(Array.prototype, key, {
                value: 123,
                writable: true,
                configurable: true
            });

            function inspectArguments(first, second) {
                var tail = Array.prototype.slice.call(arguments, 1);

                return Object.getPrototypeOf(arguments) === Array.prototype
                    && Object.getPrototypeOf(tail) === Array.prototype
                    && (key in arguments)
                    && (key in tail)
                    && tail.length === 1
                    && tail[0] === second;
            }

            inspectArguments("first", "second");
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }
}

#[cfg(test)]
mod function_call_apply_tests {

    use super::{JsError, Runtime, Value};

    #[test]
    fn function_call_forwards_receiver_and_arguments() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate("function f(a,b) { return this.base+a+b; } f.call({base:10},2,3)")
                .unwrap(),
            Value::Number(15.0)
        );
    }

    #[test]
    fn function_apply_forwards_array_arguments() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate("function f(a,b) { return this.base+a+b; } f.apply({base:10},[4,5])")
                .unwrap(),
            Value::Number(19.0)
        );
    }

    #[test]
    fn function_apply_accepts_array_like_objects() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "function f(a,b) { return this.base+a+b; }                  f.apply({base:10},{0:6,1:7,length:2})"
            ).unwrap(),
            Value::Number(23.0)
        );
    }

    #[test]
    fn function_apply_accepts_nullish_argument_lists() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate("function f() { return this.base; } f.apply({base:27},null)")
                .unwrap(),
            Value::Number(27.0)
        );
    }

    #[test]
    fn function_apply_forwards_implicit_arguments() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "function f(a,b) { return this.base+a+b; }                  function forward() { return f.apply(this,arguments); }                  forward.call({base:10},8,9)"
            ).unwrap(),
            Value::Number(27.0)
        );
    }

    #[test]
    fn native_array_constructor_supports_call_and_apply() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate("Array.call(null,4).length").unwrap(),
            Value::Number(4.0)
        );
        assert_eq!(
            runtime
                .evaluate("Array.apply(null,[1,2,3]).length")
                .unwrap(),
            Value::Number(3.0)
        );
    }

    #[test]
    fn function_bind_preserves_receiver_and_prepends_arguments() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                function sum(a, b, c) {
                    return this.base + a + b + c;
                }

                let first = sum.bind({base: 10}, 1);
                let second = first.bind({base: 100}, 2);

                let own = Object.prototype.hasOwnProperty.bind({
                    visible: true
                });

                second(3) === 16
                    && own("visible")
                    && !own("missing")
                    && first.name === "bound sum"
                    && first.length === 2
                    && second.length === 1;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn bound_interpreted_constructors_ignore_bound_this_and_preserve_instanceof() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                function Box(a, b, c) {
                    this.total = a + b + c;
                }

                let first = Box.bind({total: 999}, 10);
                let second = first.bind({total: -999}, 20);
                let item = new second(3);

                item.total === 33
                    && item instanceof Box
                    && item instanceof first
                    && item instanceof second
                    && first.name === "bound Box"
                    && first.length === 2
                    && second.length === 1
                    && second.prototype === undefined;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn bound_native_constructors_forward_arguments_and_instanceof() {
        let mut runtime = Runtime::new();

        runtime
            .register_native_constructor("Box", |arguments| Value::array(arguments.to_vec()))
            .unwrap();

        let result = runtime
            .evaluate(
                r#"
                let BoundBox = Box.bind({ignored: true}, 7);
                let item = new BoundBox(9);

                item.length === 2
                    && item[0] === 7
                    && item[1] === 9
                    && item instanceof Box
                    && item instanceof BoundBox
                    && BoundBox.name === "bound Box"
                    && BoundBox.length === 0;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn function_apply_rejects_primitive_argument_lists() {
        let mut runtime = Runtime::new();
        assert!(matches!(
            runtime.evaluate("function f() {} f.apply(null,5)"),
            Err(JsError::Type(_))
        ));
    }
}

#[cfg(test)]
mod property_key_conversion_tests {
    use super::{Runtime, Value};

    #[test]
    fn in_and_computed_properties_use_custom_to_string_keys() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var key = {
                h: "sharedUi",
                toString: function() { return this.h; }
            };
            var target = {};

            target[key] = 17;

            (key in target)
                && target[key] === 17
                && delete target[key]
                && !(key in target);
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn define_property_uses_custom_property_key_conversion() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var key = {
                h: "iteratorKey",
                toString: function() { return this.h; }
            };
            var target = {};

            Object.defineProperty(target, key, {
                value: 23,
                writable: true,
                enumerable: true,
                configurable: true
            });

            (key in target)
                && target.iteratorKey === 23
                && target[key] === 23;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn property_key_conversion_falls_back_to_value_of() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var key = {
                toString: function() { return {}; },
                valueOf: function() { return "fallbackKey"; }
            };
            var target = {};

            target[key] = 31;

            target.fallbackKey === 31 && (key in target);
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn property_key_conversion_rejects_non_primitive_results() {
        let mut runtime = Runtime::new();

        assert!(
            runtime
                .evaluate(
                    r#"
            var key = {
                toString: function() { return {}; },
                valueOf: function() { return {}; }
            };
            var target = {};
            target[key] = 1;
            "#,
                )
                .is_err()
        );
    }
}

#[cfg(test)]
mod object_builtin_tests {

    use super::{JsError, Runtime, Value};

    #[test]
    fn object_constructor_returns_object_values() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate("Object(4).toString").unwrap(),
            Value::Undefined
        );
        assert_eq!(
            runtime.evaluate("new Object().x = 5; Object(3).x").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn object_create_sets_the_requested_prototype() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let proto = { value: 12 }; let child = Object.create(proto);                  child.value + (child.extra = 3)"
            ).unwrap(),
            Value::Number(15.0)
        );
        assert_eq!(
            runtime.evaluate("Object.create(null).missing").unwrap(),
            Value::Undefined
        );
    }

    #[test]
    fn object_keys_and_property_names_enumerate_own_properties() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let item = { alpha: 1, beta: 2 };                  Object.keys(item).length + Object.getOwnPropertyNames(item).length"
            ).unwrap(),
            Value::Number(4.0)
        );
    }

    #[test]
    fn object_define_and_get_own_property_descriptor_work_for_data_properties() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "let item = {};                  Object.defineProperty(item, 'value',                    { value: 17, writable: true, enumerable: true, configurable: true });                  item.value + Object.getOwnPropertyDescriptor(item, 'value').value"
            ).unwrap(),
            Value::Number(34.0)
        );
    }

    #[test]
    fn interpreted_functions_support_bounded_expando_properties() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "function handler() {} handler.error = 'reported';                  handler.error"
            ).unwrap(),
            Value::String("reported".into())
        );
        assert_eq!(
            runtime.evaluate(
                "function handler2() {} handler2.flag = 1;                  Object.keys(handler2).length"
            ).unwrap(),
            Value::Number(1.0)
        );
    }

    #[test]
    fn function_expando_deletion_removes_own_property() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate(
                "function handler() {} handler.error = 1;                  delete handler.error; 'error' in handler"
            ).unwrap(),
            Value::Boolean(false)
        );
    }

    #[test]
    fn object_create_rejects_primitive_prototypes() {
        let mut runtime = Runtime::new();
        assert!(matches!(
            runtime.evaluate("Object.create(1)"),
            Err(JsError::Type(_))
        ));
    }
}

#[cfg(test)]
mod accessor_property_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn define_property_getter_and_setter_use_the_receiver() {
        let mut runtime = Runtime::new();
        let result = runtime
            .evaluate(
                r#"
                var backing = 2;
                var item = {};
                Object.defineProperty(item, "value", {
                    get: function() { return backing; },
                    set: function(next) { backing = next; },
                    enumerable: true,
                    configurable: true
                });
                item.value = 9;
                item.value
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Number(9.0));
    }

    #[test]
    fn inherited_accessors_receive_the_child_as_this() {
        let mut runtime = Runtime::new();
        let result = runtime
            .evaluate(
                r#"
                var prototype = {};
                Object.defineProperty(prototype, "value", {
                    get: function() { return this.stored; },
                    set: function(next) { this.stored = next; },
                    enumerable: true,
                    configurable: true
                });
                var child = Object.create(prototype);
                child.value = 17;
                child.value
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Number(17.0));
    }

    #[test]
    fn accessor_descriptor_is_visible_to_reflection_and_enumeration() {
        let mut runtime = Runtime::new();
        let result = runtime
            .evaluate(
                r#"
                var item = {};
                var getter = function() { return 4; };
                var setter = function(value) {};
                Object.defineProperty(item, "value", {
                    get: getter,
                    set: setter,
                    enumerable: true,
                    configurable: true
                });
                var descriptor = Object.getOwnPropertyDescriptor(item, "value");
                descriptor.get === getter &&
                descriptor.set === setter &&
                descriptor.enumerable &&
                Object.keys(item)[0] === "value"
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn getter_only_accessor_rejects_assignment() {
        let mut runtime = Runtime::new();
        let result = runtime.evaluate(
            r#"
                var item = {};
                Object.defineProperty(item, "value", {
                    get: function() { return 1; }
                });
                item.value = 2;
            "#,
        );

        assert!(matches!(result, Err(JsError::Type(_))));
    }
}

#[cfg(test)]
mod empty_statement_and_labeled_break_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn empty_statements_are_no_ops() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    ";;; let emptyValue = 1; { ; emptyValue = emptyValue + 1; } ; emptyValue;"
                )
                .unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn break_exits_while_for_and_for_in_loops() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let whileCount = 0; while (true) { whileCount++; break; } whileCount;")
                .unwrap(),
            Value::Number(1.0)
        );

        assert_eq!(
            runtime
                .evaluate(
                    "let forCount = 0; for (let i = 0; i < 5; i++) { if (i === 2) break; forCount++; } forCount;"
                )
                .unwrap(),
            Value::Number(2.0)
        );

        assert_eq!(
            runtime
                .evaluate(
                    "let keysCount = 0; for (let key in {a: 1, b: 2}) { keysCount++; break; } keysCount;"
                )
                .unwrap(),
            Value::Number(1.0)
        );
    }

    #[test]
    fn labeled_break_exits_nested_non_loop_statements() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                    let labelValue = 0;
                    outer: {
                        labelValue = 1;
                        inner: {
                            labelValue = 2;
                            break outer;
                            labelValue = 3;
                        }
                        labelValue = 4;
                    }
                    labelValue;
                    "#
                )
                .unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn labeled_break_exits_multiple_nested_loops() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                    let labelCount = 0;
                    outer: for (let i = 0; i < 3; i++) {
                        for (let j = 0; j < 3; j++) {
                            labelCount++;
                            break outer;
                        }
                    }
                    labelCount;
                    "#
                )
                .unwrap(),
            Value::Number(1.0)
        );
    }

    #[test]
    fn finally_preserves_a_pending_labeled_break() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                    function breakThroughFinally() {
                        let value = 0;
                        outer: {
                            try {
                                break outer;
                            } finally {
                                value = 5;
                            }
                            value = 9;
                        }
                        return value;
                    }
                    breakThroughFinally();
                    "#
                )
                .unwrap(),
            Value::Number(5.0)
        );
    }

    #[test]
    fn finally_return_overrides_a_pending_labeled_break() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                    function overrideBreak() {
                        outer: {
                            try {
                                break outer;
                            } finally {
                                return 9;
                            }
                        }
                        return 0;
                    }
                    overrideBreak();
                    "#
                )
                .unwrap(),
            Value::Number(9.0)
        );
    }

    #[test]
    fn break_identifier_remains_valid_as_a_property_name() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("({break: 4}).break").unwrap(),
            Value::Number(4.0)
        );
    }

    #[test]
    fn unmatched_breaks_are_rejected() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("break;"),
            Err(JsError::Syntax(_))
        ));
        assert!(matches!(
            runtime.evaluate("break missingLabel;"),
            Err(JsError::Syntax(_))
        ));
    }
}

#[cfg(test)]
mod scientific_number_literal_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn decimal_scientific_notation_supports_upper_and_lowercase_exponents() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("1e9").unwrap(),
            Value::Number(1_000_000_000.0)
        );
        assert_eq!(
            runtime.evaluate("1E9").unwrap(),
            Value::Number(1_000_000_000.0)
        );
        assert_eq!(runtime.evaluate("1.5e-3").unwrap(), Value::Number(0.0015));
        assert_eq!(runtime.evaluate("2e+4").unwrap(), Value::Number(20_000.0));
    }

    #[test]
    fn decimal_literals_support_leading_and_trailing_decimal_points() {
        let mut runtime = Runtime::new();

        assert_eq!(runtime.evaluate(".5").unwrap(), Value::Number(0.5));
        assert_eq!(runtime.evaluate("1.").unwrap(), Value::Number(1.0));
        assert_eq!(runtime.evaluate(".5 + 1.").unwrap(), Value::Number(1.5));
    }

    #[test]
    fn scientific_notation_works_inside_expressions() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("1E9 >>> 0").unwrap(),
            Value::Number(1_000_000_000.0)
        );
        assert_eq!(
            runtime.evaluate("1e-3 + 2E+2").unwrap(),
            Value::Number(200.001)
        );
    }

    #[test]
    fn incomplete_scientific_exponents_are_rejected() {
        let mut runtime = Runtime::new();

        for source in ["1e", "1E", "1e+", "1e-", "2.5E+"] {
            assert!(
                matches!(runtime.evaluate(source), Err(JsError::Syntax(_))),
                "Expected malformed exponent to fail: {source}"
            );
        }
    }
}

#[cfg(test)]
mod comma_expression_and_trailing_comma_tests {
    use super::{Runtime, Value};

    #[test]
    fn comma_expression_evaluates_left_to_right() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let order = 0;
                function mark(value) {
                    order = order * 10 + value;
                    return value;
                }
                let result = (mark(1), mark(2), mark(3));
                result === 3 && order === 123;
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn comma_operator_returns_the_last_expression_value() {
        let mut runtime = Runtime::new();
        assert_eq!(runtime.evaluate("1, 2, 3;").unwrap(), Value::Number(3.0));
    }

    #[test]
    fn parenthesized_comma_expression_is_one_argument() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("function pair(a, b) { return a * 10 + b; } pair((1, 2), 3);")
                .unwrap(),
            Value::Number(23.0)
        );
    }

    #[test]
    fn function_calls_accept_trailing_commas() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("function add(a, b) { return a + b; } add(1, 2,);")
                .unwrap(),
            Value::Number(3.0)
        );
    }

    #[test]
    fn function_and_arrow_parameters_accept_trailing_commas() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                function add(a, b,) { return a + b; }
                let multiply = function(a, b,) { return a * b; };
                let arrow = (a, b,) => a + b;
                add(1, 2,) + multiply(3, 4,) + arrow(5, 6,);
                "#
                )
                .unwrap(),
            Value::Number(26.0)
        );
    }

    #[test]
    fn variable_declaration_commas_remain_declarator_separators() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("var first = (1, 2), second = (3, 4); first + second;")
                .unwrap(),
            Value::Number(6.0)
        );
    }

    #[test]
    fn object_and_array_commas_remain_separators() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate(
                "let object = {a: (1, 2), b: 3,}; let array = [(4, 5), 6,]; object.a + object.b + array[0] + array[1];"
            ).unwrap(),
            Value::Number(16.0)
        );
    }
}

#[cfg(test)]
mod object_literal_accessors_and_void_tests {
    use super::{Runtime, Value};

    #[test]
    fn void_evaluates_its_operand_and_returns_undefined() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let count = 0;
                let result = void (count = 9);
                count === 9 && typeof result === "undefined";
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn object_literal_getters_and_setters_preserve_the_receiver() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let initial = 4;
                let object = {
                    initial,
                    get value() {
                        return this.initial * 2;
                    },
                    set value(next) {
                        this.initial = next / 2;
                    },
                    add(amount) {
                        return this.value + amount;
                    }
                };

                object.value = 20;
                object.add(3) + object.value;
                "#
                )
                .unwrap(),
            Value::Number(43.0)
        );
    }

    #[test]
    fn object_literal_accessor_pairs_are_enumerable() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let object = {
                    get value() { return 1; },
                    set value(next) {},
                    ordinary: 2
                };

                let descriptor = Object.getOwnPropertyDescriptor(object, "value");
                typeof descriptor.get === "function"
                    && typeof descriptor.set === "function"
                    && descriptor.enumerable === true
                    && Object.keys(object).length === 2;
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn object_literal_shorthand_properties_read_their_bindings() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate(
                "let first = 12; let second = 30; let object = {first, second}; object.first + object.second;"
            ).unwrap(),
            Value::Number(42.0)
        );
    }

    #[test]
    fn object_literal_methods_are_callable_with_the_object_as_this() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let object = {
                    base: 8,
                    multiply(factor) {
                        return this.base * factor;
                    }
                };
                object.multiply(5);
                "#
                )
                .unwrap(),
            Value::Number(40.0)
        );
    }
}

#[cfg(test)]
mod switch_statement_and_reserved_member_tests {
    use super::{Runtime, Value};

    #[test]
    fn switch_selects_matching_case_and_consumes_break() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let selected = 0;
                switch (2) {
                    case 1:
                        selected = 10;
                        break;
                    case 2:
                        selected = 20;
                        break;
                    default:
                        selected = 30;
                }
                selected;
                "#
                )
                .unwrap(),
            Value::Number(20.0)
        );
    }

    #[test]
    fn switch_falls_through_from_default_when_no_case_matches() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let result = 0;
                switch (3) {
                    case 1:
                        result += 1;
                    case 2:
                        result += 2;
                    default:
                        result += 4;
                    case 4:
                        result += 8;
                }
                result;
                "#
                )
                .unwrap(),
            Value::Number(12.0)
        );
    }

    #[test]
    fn switch_checks_cases_after_default_before_using_default() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let result = 0;
                switch (2) {
                    default:
                        result = 1;
                        break;
                    case 2:
                        result = 2;
                        break;
                }
                result;
                "#
                )
                .unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn labeled_break_propagates_out_of_switch() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let result = 0;
                outer: {
                    switch (1) {
                        case 1:
                            break outer;
                    }
                    result = 9;
                }
                result;
                "#
                )
                .unwrap(),
            Value::Number(0.0)
        );
    }

    #[test]
    fn switch_case_expressions_are_evaluated_in_order_until_a_match() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let order = 0;
                function test(value) {
                    order = order * 10 + value;
                    return value;
                }
                switch (2) {
                    case test(1):
                        order = 99;
                        break;
                    case test(2):
                        order += 3;
                        break;
                    case test(3):
                        order = 88;
                }
                order;
                "#
                )
                .unwrap(),
            Value::Number(15.0)
        );
    }

    #[test]
    fn dotted_reserved_words_work_for_objects_and_optional_chains() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let object = {
                    delete: 2,
                    default: 3,
                    case: 4,
                    switch: 5
                };
                object.delete + object.default + object.case
                    + object.switch + object?.delete;
                "#
                )
                .unwrap(),
            Value::Number(16.0)
        );
    }
}

#[cfg(test)]
mod compound_assignment_operators_tests {
    use super::{Runtime, Value};

    #[test]
    fn subtract_assign_updates_numeric_bindings_and_properties() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate(
                "let value = 20; value -= 3; let object = {count: 12}; object.count -= 5; value + object.count;"
            ).unwrap(),
            Value::Number(24.0)
        );
    }

    #[test]
    fn multiply_assign_updates_values() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let value = 6; value *= 7; value;")
                .unwrap(),
            Value::Number(42.0)
        );
    }

    #[test]
    fn divide_assign_updates_values() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let value = 84; value /= 2; value;")
                .unwrap(),
            Value::Number(42.0)
        );
    }

    #[test]
    fn remainder_assign_updates_values() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let value = 47; value %= 5; value;")
                .unwrap(),
            Value::Number(2.0)
        );
    }

    #[test]
    fn compound_assignment_evaluates_property_target_once() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let targetCount = 0;
                let rhsCount = 0;
                let object = {value: 20};

                function target() {
                    targetCount += 1;
                    return object;
                }

                function rhs() {
                    rhsCount += 1;
                    return 4;
                }

                target().value -= rhs();
                targetCount === 1 && rhsCount === 1 && object.value === 16;
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn compound_assignment_uses_accessor_setters() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                let stored = 20;
                let object = {
                    get value() { return stored; },
                    set value(next) { stored = next; }
                };
                object.value *= 2;
                stored;
                "#
                )
                .unwrap(),
            Value::Number(40.0)
        );
    }

    #[test]
    fn compound_assignment_is_right_associative() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("let a = 20; let b = 10; let c = 3; a -= b -= c; a * 100 + b;")
                .unwrap(),
            Value::Number(1307.0)
        );
    }
}

#[cfg(test)]
mod math_and_callable_regexp_tests {
    use super::{Runtime, Value};

    #[test]
    fn regexp_is_callable_without_new() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(r#"RegExp("hello", "i").test("HELLO");"#)
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn regexp_remains_constructible_with_new() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(r#"new RegExp("^ab", "i").test("ABcd");"#)
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn regexp_without_arguments_creates_an_empty_pattern() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("RegExp().test(\"\");").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn math_common_unary_and_binary_functions_work() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate(
                "Math.abs(-5) + Math.floor(4.9) + Math.ceil(2.1) + Math.pow(2, 3) + Math.sqrt(81);"
            ).unwrap(),
            Value::Number(29.0)
        );
    }

    #[test]
    fn math_min_max_and_round_work() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("Math.max(3, 9, 2) + Math.min(3, 9, 2) + Math.round(2.6);")
                .unwrap(),
            Value::Number(14.0)
        );
    }

    #[test]
    fn math_constants_and_integer_helpers_work() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("Math.imul(7, 6) + Math.clz32(1) + Math.trunc(-2.9);")
                .unwrap(),
            Value::Number(71.0)
        );
    }

    #[test]
    fn math_is_an_object_with_standard_constants() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("typeof Math === 'object' && Math.PI > 3.14 && Math.SQRT2 > 1.4;")
                .unwrap(),
            Value::Boolean(true)
        );
    }
}

#[cfg(test)]
mod native_function_expando_tests {
    use super::*;

    #[test]
    fn native_function_expandos_support_reads_calls_and_reflection() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("Array.from = function(value) { return value + 1; }; Array.from(41)")
                .unwrap(),
            Value::Number(42.0)
        );
        assert_eq!(
            runtime.evaluate("'from' in Array").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            runtime.evaluate("Object.keys(Array)[0]").unwrap(),
            Value::String("from".to_owned())
        );
        assert_eq!(
            runtime
                .evaluate("Object.getOwnPropertyNames(Array)[0]")
                .unwrap(),
            Value::String("from".to_owned())
        );
        assert_eq!(
            runtime
                .evaluate("Object.getOwnPropertyDescriptor(Array, 'from').value(41)")
                .unwrap(),
            Value::Number(42.0)
        );
        assert_eq!(
            runtime
                .evaluate(
                    "let nativeKey = ''; for (let key in Array) { nativeKey = key; } nativeKey"
                )
                .unwrap(),
            Value::String("from".to_owned())
        );
    }

    #[test]
    fn native_function_expandos_can_be_deleted() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate("Array.from = 7; delete Array.from")
                .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            runtime.evaluate("'from' in Array").unwrap(),
            Value::Boolean(false)
        );
        assert_eq!(
            runtime.evaluate("Array.from === undefined").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn native_function_name_and_length_are_non_enumerable_metadata() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime.evaluate("Array.name").unwrap(),
            Value::String("Array".to_owned())
        );
        assert_eq!(
            runtime.evaluate("Array.length").unwrap(),
            Value::Number(1.0)
        );
        assert_eq!(
            runtime.evaluate("Object.keys(Array).length").unwrap(),
            Value::Number(0.0)
        );
        assert_eq!(
            runtime.evaluate("'name' in Array").unwrap(),
            Value::Boolean(true)
        );
    }
}

#[cfg(test)]
mod object_prototype_tests {
    use super::{Runtime, Value};

    fn assert_true(runtime: &mut Runtime, source: &str) {
        let result = runtime.evaluate(source).unwrap();
        assert!(
            matches!(result, Value::Boolean(true)),
            "expected true from script; got {result:?}"
        );
    }

    #[test]
    fn ordinary_objects_and_math_inherit_object_prototype() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                Object.prototype.answer = 42;
                ({}).answer === 42 &&
                Object().answer === 42 &&
                new Object().answer === 42 &&
                Object.create(Object.prototype).answer === 42 &&
                Math.answer === 42
            "#,
        );
    }

    #[test]
    fn function_prototype_objects_inherit_object_prototype() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                Object.prototype.answer = 42;
                function Widget() {}
                Widget.prototype.answer === 42 &&
                new Widget().answer === 42
            "#,
        );
    }

    #[test]
    fn object_create_null_remains_without_a_prototype() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                Object.prototype.answer = 42;
                let bare = Object.create(null);
                bare.answer === undefined && !("answer" in bare)
            "#,
        );
    }

    #[test]
    fn object_prototype_is_non_enumerable_on_object_constructor() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                Object.keys(Object).length === 0 &&
                Object.getOwnPropertyNames(Object).length === 3 &&
                Object.getOwnPropertyNames(Object)[2] === "prototype"
            "#,
        );
    }

    #[test]
    fn object_prototypes_are_isolated_between_runtimes() {
        let mut first = Runtime::new();
        let mut second = Runtime::new();

        first
            .evaluate("Object.prototype.privateMarker = 17;")
            .unwrap();

        assert_true(&mut first, "({}).privateMarker === 17");
        assert_true(&mut second, "({}).privateMarker === undefined");
    }
}

#[cfg(test)]
mod object_prototype_method_tests {
    use super::{JsError, Runtime, Value};

    fn assert_true(runtime: &mut Runtime, source: &str) {
        let result = runtime.evaluate(source).unwrap();
        assert!(
            matches!(result, Value::Boolean(true)),
            "expected true from script; got {result:?}"
        );
    }

    #[test]
    fn object_get_prototype_of_returns_object_and_null_prototypes() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                let proto = { inherited: 7 };
                let child = Object.create(proto);
                Object.getPrototypeOf({}) === Object.prototype &&
                Object.getPrototypeOf(child) === proto &&
                Object.getPrototypeOf(Object.create(null)) === null &&
                Object.getPrototypeOf.length === 1 &&
                "getPrototypeOf" in Object
            "#,
        );
    }

    #[test]
    fn object_get_prototype_of_rejects_nullish_values() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("Object.getPrototypeOf(null)"),
            Err(JsError::Type(_))
        ));
        assert!(matches!(
            runtime.evaluate("Object.getPrototypeOf(undefined)"),
            Err(JsError::Type(_))
        ));
    }

    #[test]
    fn has_own_property_distinguishes_own_and_inherited_properties() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                let proto = { inherited: 1 };
                let child = Object.create(proto);
                child.own = 2;
                child.hasOwnProperty("own") &&
                !child.hasOwnProperty("inherited") &&
                Object.prototype.hasOwnProperty.call(child, "own") &&
                !Object.prototype.hasOwnProperty.call(child, "inherited")
            "#,
        );
    }

    #[test]
    fn is_prototype_of_walks_the_entire_prototype_chain() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                let proto = {};
                let child = Object.create(proto);
                let grandchild = Object.create(child);
                proto.isPrototypeOf(child) &&
                proto.isPrototypeOf(grandchild) &&
                Object.prototype.isPrototypeOf(grandchild) &&
                !child.isPrototypeOf(proto) &&
                !Object.prototype.isPrototypeOf(Object.create(null))
            "#,
        );
    }

    #[test]
    fn property_is_enumerable_checks_own_enumerable_properties() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                let proto = { inherited: 1 };
                let child = Object.create(proto);
                child.own = 2;
                child.propertyIsEnumerable("own") &&
                !child.propertyIsEnumerable("inherited") &&
                !Object.prototype.propertyIsEnumerable("hasOwnProperty")
            "#,
        );
    }

    #[test]
    fn object_prototype_methods_are_non_enumerable() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                Object.keys(Object.prototype).length === 0 &&
                Object.getOwnPropertyNames(Object.prototype).length === 3 &&
                Object.getOwnPropertyDescriptor(
                    Object.prototype, "hasOwnProperty"
                ).enumerable === false
            "#,
        );
    }

    #[test]
    fn for_in_skips_object_prototype_methods() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                let names = [];
                for (let key in Object.prototype) {
                    names.push(key);
                }
                names.length === 0
            "#,
        );
    }

    #[test]
    fn has_own_property_supports_primitive_string_receivers() {
        let mut runtime = Runtime::new();
        assert_true(
            &mut runtime,
            r#"
                Object.prototype.hasOwnProperty.call("abc", "1") &&
                Object.prototype.propertyIsEnumerable.call("abc", "1") &&
                !Object.prototype.hasOwnProperty.call("abc", "4")
            "#,
        );
    }

    #[test]
    fn has_own_property_rejects_nullish_call_receivers() {
        let mut runtime = Runtime::new();
        assert!(matches!(
            runtime.evaluate("Object.prototype.hasOwnProperty.call(null, 'x')"),
            Err(JsError::Type(_))
        ));
    }
}

#[cfg(test)]
mod math_random_tests {
    use super::{Runtime, Value};

    #[test]
    fn math_random_returns_numbers_in_the_half_open_unit_interval() {
        let mut runtime = Runtime::new();

        for _ in 0..100 {
            let result = runtime.evaluate("Math.random()").unwrap();
            match result {
                Value::Number(number) => {
                    assert!(number.is_finite());
                    assert!((0.0..1.0).contains(&number));
                }
                other => panic!("Math.random returned an unexpected value: {other:?}"),
            }
        }
    }

    #[test]
    fn math_random_is_callable_and_available_as_a_math_property() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "typeof Math.random === 'function' && \
                     Math.random() >= 0 && Math.random() < 1"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }
}

#[cfg(test)]
mod promise_builtin_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn promise_executor_can_resolve_and_chain_handlers() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var result = 0;
                new Promise(function(resolve) {
                    resolve(4);
                })
                .then(function(value) {
                    return value + 3;
                })
                .then(function(value) {
                    result = value;
                });
                result;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Number(7.0));
    }

    #[test]
    fn pending_promise_runs_reaction_when_resolved_later() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var finishPromise;
                var result = 0;
                var pending = new Promise(function(resolve) {
                    finishPromise = resolve;
                });
                pending.then(function(value) {
                    result = value;
                });
                finishPromise(19);
                result;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Number(19.0));
    }

    #[test]
    fn promise_catch_receives_rejection_reason() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var result = "";
                Promise.reject("expected failure").catch(function(reason) {
                    result = reason;
                });
                result;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::String("expected failure".into()));
    }

    #[test]
    fn promise_resolve_and_finally_preserve_the_value() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var result = 0;
                Promise.resolve(6)
                    .finally(function() {
                        result = 1;
                    })
                    .then(function(value) {
                        result = result + value;
                    });
                result;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Number(7.0));
    }

    #[test]
    fn promise_rejects_when_executor_throws() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var result = "";
                new Promise(function() {
                    throw "executor failed";
                }).catch(function(reason) {
                    result = reason;
                });
                result;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::String("executor failed".into()));
    }

    #[test]
    fn promise_uses_first_settlement_only() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var result = 0;
                new Promise(function(resolve, reject) {
                    resolve(12);
                    reject(99);
                    resolve(100);
                }).then(function(value) {
                    result = value;
                });
                result;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Number(12.0));
    }

    #[test]
    fn promise_executor_must_be_callable_and_constructor_requires_new() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("new Promise(7)"),
            Err(JsError::Type(_))
        ));
        assert!(matches!(
            runtime.evaluate("Promise(function(resolve) { resolve(1); })"),
            Err(JsError::Type(_))
        ));
    }
}

#[cfg(test)]
mod function_hoisting_regression_tests {
    use super::{Runtime, Value};

    #[test]
    fn closure_can_call_a_function_declared_later_in_the_same_body() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                function make() {
                    var invoke = function() {
                        return later();
                    };
                    return invoke();

                    function later() {
                        return 42;
                    }
                }
                make();
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Number(42.0));
    }

    #[test]
    fn sibling_function_declarations_can_reference_each_other() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                function make() {
                    return first(3);

                    function first(n) {
                        return n === 0 ? 11 : second(n - 1);
                    }

                    function second(n) {
                        return n === 0 ? 22 : first(n - 1);
                    }
                }
                make();
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Number(22.0));
    }
}

#[cfg(test)]
mod unicode_identifier_regression_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn escaped_unicode_identifier_matches_its_literal_spelling() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(r#"var \u0275prov = { token: 42 }; ɵprov.token;"#)
            .unwrap();

        assert_eq!(value, Value::Number(42.0));
    }

    #[test]
    fn braced_unicode_identifier_escape_is_supported() {
        let mut runtime = Runtime::new();

        let value = runtime.evaluate(r#"var \u{275}prov = 19; ɵprov;"#).unwrap();

        assert_eq!(value, Value::Number(19.0));
    }

    #[test]
    fn invalid_unicode_escape_is_rejected_at_identifier_start() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate(r#"var \u0030name = 1;"#),
            Err(JsError::Syntax(_))
        ));
    }
}

#[cfg(test)]
mod lexical_declaration_instantiation_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn hoisted_function_closure_captures_later_let_binding() {
        let mut runtime = Runtime::new();

        runtime
            .evaluate(
                r#"
                function makeCounter() {
                    let count = 0;
                    function increment() {
                        count = count + 1;
                        return count;
                    }
                    return increment;
                }
                var counter = makeCounter();
                var first = counter();
                var second = counter();
                "#,
            )
            .unwrap();

        assert_eq!(runtime.get_global("first"), Some(Value::Number(1.0)));
        assert_eq!(runtime.get_global("second"), Some(Value::Number(2.0)));
    }

    #[test]
    fn captured_lexical_binding_remains_uninitialized_until_declaration() {
        let mut runtime = Runtime::new();

        let reader = runtime
            .evaluate(
                r#"
                function makeReader() {
                    function readValue() {
                        return value;
                    }
                    return readValue;
                    let value = 5;
                }
                makeReader();
                "#,
            )
            .unwrap();

        assert!(matches!(
            runtime.call_value(reader, vec![]),
            Err(JsError::Reference(_))
        ));
    }
}

#[cfg(test)]
mod function_var_hoisting_tests {
    use super::{Runtime, Value};

    #[test]
    fn closures_capture_var_bindings_declared_later_in_the_function_body() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                function makeReader() {
                    function readValue() {
                        return laterValue;
                    }
                    var laterValue = 37;
                    return readValue();
                }
                makeReader();
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Number(37.0));
    }

    #[test]
    fn var_declarations_inside_try_blocks_are_hoisted_before_closures_capture_them() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                function initialize() {
                    try {
                        var first = 1,
                            readLater = function() { return laterValue; },
                            laterValue = "after";
                        return readLater();
                    } catch (error) {
                        return "caught";
                    }
                }
                initialize();
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::String("after".into()));
    }

    #[test]
    fn var_bindings_in_for_in_are_hoisted_for_sibling_closures() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                function run() {
                    function readLoopValue() {
                        return loopValue;
                    }

                    for (var loopValue in { answer: 42 }) {
                    }

                    return readLoopValue();
                }
                run();
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::String("answer".into()));
    }

    #[test]
    fn nested_var_initializer_updates_the_function_binding_not_outer_binding() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                function outer() {
                    var value = "outer";

                    function inner() {
                        if (true) {
                            var value = "inner";
                        }
                        return value;
                    }

                    return inner();
                }
                outer();
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::String("inner".into()));
    }

    #[test]
    fn var_binding_is_shared_with_a_hoisted_sibling_function() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                function makeReader() {
                    var laterValue = 29;
                    return readValue();

                    function readValue() {
                        return laterValue;
                    }
                }
                makeReader();
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Number(29.0));
    }
}

#[cfg(test)]
mod radix_numeric_literal_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn hexadecimal_binary_and_octal_literals_are_supported() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate("0x10 === 16 && 0b101 === 5 && 0o17 === 15")
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn radix_prefix_requires_at_least_one_valid_digit() {
        let mut runtime = Runtime::new();

        assert!(matches!(runtime.evaluate("0x;"), Err(JsError::Syntax(_))));
        assert!(matches!(runtime.evaluate("0b2;"), Err(JsError::Syntax(_))));
    }
}

#[cfg(test)]
mod do_while_and_bitwise_assignment_tests {
    use super::{Runtime, Value};

    #[test]
    fn do_while_executes_body_before_testing_condition() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate("var count=0; do { count++; } while (count < 3); count;")
            .unwrap();
        assert_eq!(value, Value::Number(3.0));
    }

    #[test]
    fn do_while_consumes_unlabeled_break() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate("var count=0; do { count++; break; } while (true); count;")
            .unwrap();
        assert_eq!(value, Value::Number(1.0));
    }

    #[test]
    fn do_while_propagates_return() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                "function read(){ var count=0; do { count++; if(count===2) return count; } while(true); return 0; } read();",
            )
            .unwrap();
        assert_eq!(value, Value::Number(2.0));
    }

    #[test]
    fn labeled_break_exits_do_while() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate("var count=0; outer: do { count++; break outer; } while(true); count;")
            .unwrap();
        assert_eq!(value, Value::Number(1.0));
    }

    #[test]
    fn bitwise_compound_assignments_update_bindings() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                "var a=15; a &= 6; var b=12; b |= 3; var c=7; c ^= 2; a===6 && b===15 && c===5;",
            )
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn bitwise_compound_assignments_update_object_properties() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate("var object={value:7}; object.value ^= 3; object.value === 4;")
            .unwrap();
        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod variable_declarator_limit_tests {
    use super::{Runtime, Value};

    fn many_initializers(count: usize) -> String {
        (0..count)
            .map(|index| format!("item{index} = {index}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn ordinary_var_statement_accepts_more_than_255_declarators() {
        let mut runtime = Runtime::new();
        let declarations = many_initializers(300);

        runtime.evaluate(&format!("var {declarations};")).unwrap();

        let value = runtime.evaluate("item299 === 299").unwrap();
        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn for_initializer_accepts_more_than_255_var_declarators() {
        let mut runtime = Runtime::new();
        let declarations = many_initializers(300);

        let value = runtime
            .evaluate(&format!("for (var {declarations}; false;) {{}} true;"))
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod browser_compatibility_method_tests {
    use super::{Runtime, Value};

    #[test]
    fn array_shift_moves_elements_and_preserves_sparse_holes() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            let values = [1, 2, 3];
            delete values[1];
            let first = values.shift();

            first === 1
                && values.length === 2
                && !("0" in values)
                && values[1] === 3
                && values.shift() === undefined
                && values.length === 1
                && values[0] === 3;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_index_of_supports_from_index_holes_and_generic_call() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            let values = [1, 2, 3, 2];
            delete values[1];

            values.indexOf(2) === 3
                && values.indexOf(2, -2) === 3
                && values.indexOf(1, 1) === -1
                && values.indexOf(9) === -1
                && Array.prototype.indexOf.call([4, 5, 4], 4) === 0;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_includes_supports_holes_nan_from_index_and_generic_receivers() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var values = [1, 2, NaN];
                delete values[0];

                values.includes(undefined)
                    && values.includes(NaN)
                    && values.includes(2, -2)
                    && !values.includes(2, 2)
                    && Array.prototype.includes.call(
                        { 0: "found", length: 1 },
                        "found"
                    )
                    && (function() {
                        var sparse = [1];
                        delete sparse[0];
                        return sparse.includes(undefined);
                    })()
                    && Array.prototype.includes.length === 1
                    && Object.keys(Array.prototype).indexOf("includes") === -1;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_splice_removes_and_inserts_items_in_place() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "var values = [1, 2, 3, 4]; \
                 var removed = values.splice(1, 2, 'a', 'b', 'c'); \
                 removed.length === 2 && removed[0] === 2 && removed[1] === 3 && \
                 values.length === 5 && values[0] === 1 && \
                 values[1] === 'a' && values[2] === 'b' && \
                 values[3] === 'c' && values[4] === 4 && \
                 values.splice(-1, 1)[0] === 4 && values.length === 4",
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_splice_preserves_holes_in_removed_and_remaining_arrays() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "var values = [0, 1, 2, 3, 4]; \
                 delete values[1]; delete values[3]; delete values[4]; \
                 var removed = values.splice(1, 3, 'x'); \
                 removed.length === 3 && !(0 in removed) && \
                 (1 in removed) && removed[1] === 2 && !(2 in removed) && \
                 values.length === 3 && values[0] === 0 && \
                 values[1] === 'x' && !(2 in values)",
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_splice_no_arguments_is_a_no_op_and_method_is_non_enumerable() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "var values = [1, 2, 3]; \
                 var removed = values.splice(); \
                 removed.length === 0 && values.length === 3 && \
                 Array.prototype.splice.length === 2 && \
                 Object.keys(Array.prototype).indexOf('splice') === -1 && \
                 Array.prototype.splice.call(values, 1, undefined).length === 0",
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_slice_copies_ranges_and_supports_negative_indices() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "var source = [0, 1, 2, 3, 4]; \
                 var sliced = source.slice(-3, -1); \
                 sliced.length === 2 && sliced[0] === 2 && sliced[1] === 3 && \
                 source.length === 5 && source[2] === 2 && \
                 source.slice(2).length === 3 && \
                 source.slice(1, undefined).length === 4",
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_slice_preserves_sparse_holes_and_undefined_values() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "var source = [0, 1, 2, 3]; \
                 delete source[1]; \
                 source[2] = undefined; \
                 var sliced = source.slice(1, 4); \
                 sliced.length === 3 && \
                 !(0 in sliced) && \
                 (1 in sliced) && sliced[1] === undefined && \
                 (2 in sliced) && sliced[2] === 3 && \
                 (1 in source) === false",
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_slice_is_non_enumerable_and_supports_prototype_call() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                "var source = [4, 5, 6]; \
                 var sliced = Array.prototype.slice.call(source, 1, 2); \
                 sliced.length === 1 && sliced[0] === 5 && \
                 Array.prototype.slice.length === 2 && \
                 Object.keys(Array.prototype).indexOf('slice') === -1",
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_concat_flattens_one_level_and_preserves_sparse_holes() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let first = [1, 2, 3];
                delete first[1];

                let result = first.concat([4, 5], 6, [7]);

                result.length === 7
                    && result[0] === 1
                    && !("1" in result)
                    && result[1] === undefined
                    && result[2] === 3
                    && result[3] === 4
                    && result[4] === 5
                    && result[5] === 6
                    && result[6] === 7
                    && first.length === 3;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_concat_supports_prototype_call_and_does_not_mutate_inputs() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let first = [1, 2];
                let second = [3];
                let result = Array.prototype.concat.call(first, second, 4);

                result.length === 4
                    && result[0] === 1
                    && result[1] === 2
                    && result[2] === 3
                    && result[3] === 4
                    && first.length === 2
                    && second.length === 1
                    && Object.keys(Array.prototype).indexOf("concat") === -1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_sort_uses_stable_lexical_order_and_mutates_receiver() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = ["b", "a", "b", "10", "2"];
                let original = values;
                let result = values.sort();

                result === original
                    && values[0] === "10"
                    && values[1] === "2"
                    && values[2] === "a"
                    && values[3] === "b"
                    && values[4] === "b"
                    && Array.prototype.sort.length === 1
                    && Object.keys(Array.prototype).indexOf("sort") === -1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_sort_supports_numeric_comparators_and_stable_ties() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [
                    { key: 2, id: "first" },
                    { key: 1, id: "middle" },
                    { key: 2, id: "second" }
                ];

                let original = values;
                let result = values.sort((left, right) => left.key - right.key);

                result === original
                    && values[0].id === "middle"
                    && values[1].id === "first"
                    && values[2].id === "second";
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_sort_places_undefined_before_sparse_holes() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [10, undefined, 2, 1, 7];
                delete values[4];

                let result = values.sort((left, right) => left - right);

                result === values
                    && values.length === 5
                    && values[0] === 1
                    && values[1] === 2
                    && values[2] === 10
                    && values[3] === undefined
                    && ("3" in values)
                    && !("4" in values);
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_sort_propagates_comparator_errors_without_committing_partial_sort() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let values = [3, 2, 1];
                let threw = false;

                try {
                    values.sort(function(left, right) {
                        throw new Error("comparison failed");
                    });
                } catch (error) {
                    threw = true;
                }

                threw
                    && values.length === 3
                    && values[0] === 3
                    && values[1] === 2
                    && values[2] === 1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_sort_rejects_invalid_comparators_and_frozen_arrays() {
        let mut runtime = Runtime::new();

        assert!(runtime.evaluate("[1, 2].sort(3);").is_err());
        assert!(
            runtime
                .evaluate("Array.prototype.sort.call({}, function(a, b) { return a - b; });")
                .is_err()
        );
        assert!(runtime.evaluate("Object.freeze([2, 1]).sort();").is_err());
    }

    #[test]
    fn string_index_of_supports_offsets_and_empty_search() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            let text = "alpha-beta-beta";

            text.indexOf("beta") === 6
                && text.indexOf("beta", 7) === 11
                && text.indexOf("missing") === -1
                && text.indexOf("", 4) === 4
                && text.indexOf("", 100) === text.length;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn string_last_index_of_supports_positions_and_empty_search() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            let text = "alpha-beta-beta";

            text.lastIndexOf("beta") === 11
                && text.lastIndexOf("beta", 8) === 6
                && text.lastIndexOf("beta", 5) === -1
                && text.lastIndexOf("beta", undefined) === 11
                && text.lastIndexOf("beta", -1) === -1
                && text.lastIndexOf("", 4) === 4
                && text.lastIndexOf("", 100) === text.length
                && text.lastIndexOf("missing") === -1
                && "undefined".lastIndexOf() === 0
                && "alpha".lastIndexOf("a", NaN) === 0
                && "alpha".lastIndexOf("a", Infinity) === 4
                && "alpha".lastIndexOf("a", -1) === 0
                && "alpha".lastIndexOf("a", -Infinity) === 0
                && "alpha".lastIndexOf("", -1) === 0
                && "aaa".lastIndexOf("aa") === 1
                && "😀a😀".lastIndexOf("😀") === 2
                && "😀a😀".lastIndexOf("😀", 1) === 0
                && "123".lastIndexOf(2) === 1
                && "abc".lastIndexOf.length === 1;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn string_slice_supports_ranges_negative_indices_and_prototype_call() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                let text = "alpha-beta";

                text.slice() === "alpha-beta"
                    && text.slice(1) === "lpha-beta"
                    && text.slice(1, 5) === "lpha"
                    && text.slice(-4) === "beta"
                    && text.slice(-8, -4) === "pha-"
                    && text.slice(4, 1) === ""
                    && text.slice(undefined, 5) === "alpha"
                    && text.slice(2, undefined) === "pha-beta"
                    && text.slice(100) === ""
                    && "".slice() === ""
                    && "A😀B".slice(1, 2) === "😀"
                    && "A😀B".slice(-2, -1) === "😀"
                    && String.prototype.slice.call("Browser", 1, 4) === "row"
                    && String.prototype.slice.call(123, 1) === "23"
                    && String.prototype.slice.length === 2
                    && Object.keys(String.prototype).indexOf("slice") === -1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]

    fn string_substring_supports_ranges_swapped_bounds_and_generic_receivers() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var text = "alpha-beta";

                text.substring() === "alpha-beta"
                    && text.substring(1) === "lpha-beta"
                    && text.substring(1, 5) === "lpha"
                    && text.substring(4, 1) === "lph"
                    && text.substring(-4, 3) === "alp"
                    && text.substring(2, undefined) === "pha-beta"
                    && text.substring(undefined, 5) === "alpha"
                    && text.substring(100) === ""
                    && text.substring(3, 3) === ""
                    && "A😀B".substring(1, 2) === "😀"
                    && String.prototype.substring.call("Browser", 1, 4) === "row"
                    && String.prototype.substring.call(123, 1) === "23"
                    && String.prototype.substring.length === 2
                    && Object.keys(String.prototype).indexOf("substring") === -1;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn string_constructor_and_from_char_code_are_available() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            String() === ""
                && String(null) === "null"
                && String(undefined) === "undefined"
                && String(42) === "42"
                && String.fromCharCode(75, 97, 116, 122) === "Katz";
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn native_and_interpreted_functions_expose_to_string() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            function sample(value) { return value; }

            sample.toString().indexOf("function sample") === 0
                && Promise.toString().indexOf("function Promise") === 0
                && String.toString().indexOf("function String") === 0;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn string_primitives_expose_to_string_and_value_of() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            "Katz".toString() === "Katz"
                && "Katz".valueOf() === "Katz"
                && String.prototype.toString.call("Browser") === "Browser";
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn number_constructor_and_static_helpers_are_available() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            Number() === 0
                && Number("42") === 42
                && Number("0x10") === 16
                && Number("") === 0
                && Number.isFinite(1)
                && !Number.isFinite("1")
                && Number.isNaN(Number("no"))
                && Number.isInteger(12)
                && !Number.isInteger(12.5)
                && Number.isSafeInteger(Number.MAX_SAFE_INTEGER)
                && Number.parseInt("2a", 16) === 42
                && parseFloat("12.5px") === 12.5;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn number_to_string_supports_radices_and_fractional_values() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            (35).toString(36) === "z"
                && (10).toString(2) === "1010"
                && (1.5).toString(2) === "1.1"
                && (12).toString() === "12"
                && Number.prototype.toString.call(255, 16) === "ff"
                && new Number(42).toString() === "42";
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn number_to_string_rejects_invalid_radices() {
        let mut runtime = Runtime::new();

        assert!(runtime.evaluate("(1).toString(1)").is_err());
        assert!(runtime.evaluate("(1).toString(37)").is_err());
    }

    #[test]
    fn shift_compound_assignments_match_bitwise_shift_semantics() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            let left = 1;
            left <<= 3;

            let right = -8;
            right >>= 2;

            let unsigned = -1;
            unsigned >>>= 1;

            left === 8
                && right === -2
                && unsigned === 2147483647;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod uint8_array_builtin_tests {
    use super::{Runtime, Value};

    #[test]
    fn constructor_clamps_values_and_exposes_indexed_byte_properties() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var bytes = new Uint8Array([1, 257, -1, 2.9]);
                bytes[0] = 258;
                bytes[9] = 7;

                bytes.length === 4
                    && bytes.byteLength === 4
                    && bytes.byteOffset === 0
                    && bytes.BYTES_PER_ELEMENT === 1
                    && Uint8Array.BYTES_PER_ELEMENT === 1
                    && bytes[0] === 2
                    && bytes[1] === 1
                    && bytes[2] === 255
                    && bytes[3] === 2
                    && bytes[9] === undefined
                    && ("0" in bytes)
                    && !("4" in bytes);
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn constructor_accepts_lengths_and_array_like_objects() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var zeros = new Uint8Array(3);
                var fromObject = new Uint8Array({
                    length: 3,
                    0: 8,
                    1: 260,
                    2: -2
                });

                zeros.length === 3
                    && zeros[0] === 0
                    && zeros[1] === 0
                    && zeros[2] === 0
                    && fromObject[0] === 8
                    && fromObject[1] === 4
                    && fromObject[2] === 254;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn prototype_slice_returns_a_separate_typed_array_and_supports_call() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var bytes = new Uint8Array([10, 20, 30, 40]);
                var first = bytes.slice(1, 3);
                var second = Uint8Array.prototype.slice.call(bytes, -2);

                first instanceof Uint8Array
                    && second instanceof Uint8Array
                    && first.length === 2
                    && first[0] === 20
                    && first[1] === 30
                    && second.length === 2
                    && second[0] === 30
                    && second[1] === 40
                    && first[0] !== bytes[0];
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_buffer_and_uint8_array_views_share_and_copy_bytes() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var buffer = new ArrayBuffer(4);
                var bytes = new Uint8Array(buffer);
                bytes[1] = 17;
                bytes[2] = 33;

                var view = new Uint8Array(buffer, 1, 2);
                var bufferCopy = buffer.slice(1, 3);
                var typedCopy = bytes.slice(1, 3);

                buffer instanceof ArrayBuffer
                    && buffer.byteLength === 4
                    && view.buffer === buffer
                    && view.byteOffset === 1
                    && view.byteLength === 2
                    && view.length === 2
                    && view[0] === 17
                    && view[1] === 33
                    && bufferCopy instanceof ArrayBuffer
                    && bufferCopy.byteLength === 2
                    && bufferCopy !== buffer
                    && typedCopy instanceof Uint8Array
                    && typedCopy.buffer !== buffer
                    && typedCopy.byteOffset === 0
                    && typedCopy[0] === 17
                    && typedCopy[1] === 33
                    && ArrayBuffer.isView(bytes)
                    && !ArrayBuffer.isView(buffer);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_prototype_and_slice_are_available_to_bootstrap_checks() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                typeof Uint8Array === "function"
                    && typeof Uint8Array.prototype.slice === "function"
                    && Uint8Array.prototype.BYTES_PER_ELEMENT === 1
                    && Uint8Array.BYTES_PER_ELEMENT === 1
                    && (new Uint8Array(1)) instanceof Uint8Array;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn constructor_rejects_negative_lengths_and_calls_without_new() {
        let mut runtime = Runtime::new();

        assert!(runtime.evaluate("new Uint8Array(-1)").is_err());
        assert!(runtime.evaluate("Uint8Array(2)").is_err());
    }
}

#[cfg(test)]
mod uint32_array_builtin_tests {
    use super::{Runtime, Value};

    #[test]
    fn constructor_converts_values_to_unsigned_32_bit_elements() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var words = new Uint32Array([1, 0x12345678, -1, 4294967297, 2.9]);
                words[0] = 4294967298;
                words[10] = 7;

                words.length === 5
                    && words.byteLength === 20
                    && words.byteOffset === 0
                    && words.BYTES_PER_ELEMENT === 4
                    && Uint32Array.BYTES_PER_ELEMENT === 4
                    && words[0] === 2
                    && words[1] === 0x12345678
                    && words[2] === 4294967295
                    && words[3] === 1
                    && words[4] === 2
                    && words[10] === undefined
                    && ("0" in words)
                    && !("5" in words);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_buffer_views_share_bytes_with_uint8_array() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var buffer = new ArrayBuffer(12);
                var words = new Uint32Array(buffer, 4, 2);
                var bytes = new Uint8Array(buffer);
                words[0] = 0x12345678;

                var secondView = new Uint32Array(buffer, 4, 2);
                bytes[4] = bytes[4] + 1;

                words.buffer === buffer
                    && words.byteOffset === 4
                    && words.byteLength === 8
                    && words.length === 2
                    && secondView[0] === words[0]
                    && words[0] !== 0x12345678
                    && bytes.length === 12
                    && ArrayBuffer.isView(words)
                    && ArrayBuffer.isView(bytes)
                    && !ArrayBuffer.isView(buffer);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn slice_copies_elements_into_a_separate_buffer() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var words = new Uint32Array([10, 20, 30, 40]);
                var copy = words.slice(1, 3);

                copy instanceof Uint32Array
                    && copy.length === 2
                    && copy.byteLength === 8
                    && copy.byteOffset === 0
                    && copy[0] === 20
                    && copy[1] === 30
                    && copy.buffer !== words.buffer
                    && Uint32Array.prototype.constructor === Uint32Array
                    && typeof Uint32Array.prototype.slice === "function";
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_accepts_lengths_and_array_like_objects() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var zeros = new Uint32Array(2);
                var values = new Uint32Array({
                    length: 3,
                    0: -1,
                    1: 4294967298,
                    2: 3.9
                });

                zeros.length === 2
                    && zeros[0] === 0
                    && zeros[1] === 0
                    && values[0] === 4294967295
                    && values[1] === 2
                    && values[2] === 3;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_rejects_misaligned_and_out_of_bounds_views() {
        let mut runtime = Runtime::new();

        assert!(
            runtime
                .evaluate("new Uint32Array(new ArrayBuffer(8), 2)")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("new Uint32Array(new ArrayBuffer(8), 4, 2)")
                .is_err()
        );
        assert!(runtime.evaluate("Uint32Array(2)").is_err());
    }
}

#[cfg(test)]
mod float32_array_builtin_tests {
    use super::{Runtime, Value};

    #[test]
    fn constructor_converts_values_to_float32_elements() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var values = new Float32Array([1.5, 0.1, -2, 3.9]);
                values[0] = 2.25;
                values[8] = 9;

                values.length === 4
                    && values.byteLength === 16
                    && values.byteOffset === 0
                    && values.BYTES_PER_ELEMENT === 4
                    && Float32Array.BYTES_PER_ELEMENT === 4
                    && values[0] === 2.25
                    && values[1] > 0.1
                    && values[1] < 0.100001
                    && values[2] === -2
                    && values[3] > 3.899999
                    && values[3] < 3.900001
                    && values[8] === undefined
                    && ("0" in values)
                    && !("4" in values);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_buffer_views_share_bytes_with_other_typed_arrays() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var buffer = new ArrayBuffer(8);
                var floats = new Float32Array(buffer);
                var bytes = new Uint8Array(buffer);
                floats[0] = 1;

                var secondView = new Float32Array(buffer, 0, 2);
                bytes[0] = (bytes[0] + 1) % 256;

                floats.buffer === buffer
                    && floats.byteOffset === 0
                    && floats.byteLength === 8
                    && floats.length === 2
                    && secondView[0] === floats[0]
                    && floats[0] !== 1
                    && ArrayBuffer.isView(floats)
                    && ArrayBuffer.isView(bytes)
                    && !ArrayBuffer.isView(buffer);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn slice_copies_float32_elements_into_a_separate_buffer() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var values = new Float32Array([1.5, 2.5, 3.5, 4.5]);
                var copy = values.slice(1, 3);

                copy instanceof Float32Array
                    && copy.length === 2
                    && copy.byteLength === 8
                    && copy.byteOffset === 0
                    && copy[0] === 2.5
                    && copy[1] === 3.5
                    && copy.buffer !== values.buffer
                    && Float32Array.prototype.constructor === Float32Array
                    && typeof Float32Array.prototype.slice === "function";
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_accepts_lengths_and_array_like_objects() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var zeros = new Float32Array(2);
                var values = new Float32Array({
                    length: 3,
                    0: 1.25,
                    1: -2.5,
                    2: 3.75
                });

                zeros.length === 2
                    && zeros[0] === 0
                    && zeros[1] === 0
                    && values[0] === 1.25
                    && values[1] === -2.5
                    && values[2] === 3.75;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_rejects_misaligned_and_out_of_bounds_views() {
        let mut runtime = Runtime::new();

        assert!(
            runtime
                .evaluate("new Float32Array(new ArrayBuffer(8), 2)")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("new Float32Array(new ArrayBuffer(8), 4, 2)")
                .is_err()
        );
        assert!(runtime.evaluate("Float32Array(2)").is_err());
    }
}

#[cfg(test)]
mod float64_array_builtin_tests {
    use super::{Runtime, Value};

    #[test]
    fn constructor_preserves_float64_values_and_indexed_properties() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var values = new Float64Array([0.1, -2.5, 3.9]);
                values[0] = 0.25;
                values[8] = 9;

                values.length === 3
                    && values.byteLength === 24
                    && values.byteOffset === 0
                    && values.BYTES_PER_ELEMENT === 8
                    && Float64Array.BYTES_PER_ELEMENT === 8
                    && values[0] === 0.25
                    && values[1] === -2.5
                    && values[2] === 3.9
                    && values[8] === undefined
                    && ("0" in values)
                    && !("3" in values);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn array_buffer_views_share_bytes_with_uint8_array() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var buffer = new ArrayBuffer(16);
                var values = new Float64Array(buffer, 8, 1);
                var bytes = new Uint8Array(buffer);
                values[0] = 1;

                var secondView = new Float64Array(buffer, 8, 1);
                bytes[8] = (bytes[8] + 1) % 256;

                values.buffer === buffer
                    && values.byteOffset === 8
                    && values.byteLength === 8
                    && values.length === 1
                    && secondView[0] === values[0]
                    && values[0] !== 1
                    && ArrayBuffer.isView(values)
                    && ArrayBuffer.isView(bytes)
                    && !ArrayBuffer.isView(buffer);
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn slice_copies_float64_elements_to_a_separate_buffer() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var values = new Float64Array([1.5, 2.5, 3.5, 4.5]);
                var copy = values.slice(1, 3);

                copy instanceof Float64Array
                    && copy.length === 2
                    && copy.byteLength === 16
                    && copy.byteOffset === 0
                    && copy[0] === 2.5
                    && copy[1] === 3.5
                    && copy.buffer !== values.buffer
                    && Float64Array.prototype.constructor === Float64Array
                    && typeof Float64Array.prototype.slice === "function";
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_accepts_lengths_and_array_like_objects() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
                var zeros = new Float64Array(2);
                var values = new Float64Array({
                    length: 3,
                    0: 1.25,
                    1: -2.5,
                    2: 3.75
                });

                zeros.length === 2
                    && zeros[0] === 0
                    && zeros[1] === 0
                    && values[0] === 1.25
                    && values[1] === -2.5
                    && values[2] === 3.75;
                "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_rejects_misaligned_and_out_of_bounds_views() {
        let mut runtime = Runtime::new();

        assert!(
            runtime
                .evaluate("new Float64Array(new ArrayBuffer(16), 4)")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("new Float64Array(new ArrayBuffer(16), 8, 2)")
                .is_err()
        );
        assert!(runtime.evaluate("Float64Array(2)").is_err());
    }
}

#[cfg(test)]
mod data_view_builtin_tests {
    use super::{Runtime, Value};

    #[test]
    fn constructor_exposes_buffer_offset_and_length() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var buffer = new ArrayBuffer(16);
            var view = new DataView(buffer, 4, 8);

            view instanceof DataView
                && view.buffer === buffer
                && view.byteOffset === 4
                && view.byteLength === 8
                && DataView.prototype.constructor === DataView
                && typeof DataView.prototype.getUint32 === "function"
                && typeof DataView.prototype.setFloat64 === "function";
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn integer_getters_and_setters_support_both_byte_orders() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var buffer = new ArrayBuffer(16);
            var view = new DataView(buffer);

            view.setUint32(0, 0x12345678);
            view.setUint16(4, 0x1234, true);
            view.setInt8(6, -2);
            view.setInt16(8, -1234, true);
            view.setInt32(12, -123456);

            view.getUint32(0) === 0x12345678
                && view.getUint32(0, true) === 0x78563412
                && view.getUint16(4, true) === 0x1234
                && view.getUint16(4) === 0x3412
                && view.getInt8(6) === -2
                && view.getInt16(8, true) === -1234
                && view.getInt32(12) === -123456;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn floating_point_accessors_and_uint8_views_share_storage() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var buffer = new ArrayBuffer(16);
            var view = new DataView(buffer);
            var bytes = new Uint8Array(buffer);

            view.setFloat32(0, 1.5, true);
            view.setFloat64(4, 2.25, true);
            view.setUint8(12, 255);

            view.getFloat32(0, true) === 1.5
                && view.getFloat64(4, true) === 2.25
                && bytes[12] === 255
                && view.getUint8(12) === 255
                && view.buffer === bytes.buffer;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn constructor_and_accessors_reject_out_of_bounds_ranges() {
        let mut runtime = Runtime::new();

        assert!(runtime.evaluate("new DataView()").is_err());
        assert!(
            runtime
                .evaluate("new DataView(new ArrayBuffer(4), 5)")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("new DataView(new ArrayBuffer(4), 2, 3)")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("new DataView(new ArrayBuffer(4), -1)")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("var v = new DataView(new ArrayBuffer(4)); v.getUint32(1)")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("var v = new DataView(new ArrayBuffer(4)); v.setFloat64(0, 1)")
                .is_err()
        );
        assert!(runtime.evaluate("DataView(new ArrayBuffer(4))").is_err());
    }
}

#[cfg(test)]
mod typed_array_set_subarray_tests {
    use super::{Runtime, Value};

    #[test]
    fn uint8_set_and_subarray_share_storage() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var buffer = new ArrayBuffer(8);
            var bytes = new Uint8Array(buffer);
            bytes.set([10, 20, 30, 40], 2);

            var view = bytes.subarray(2, 6);
            view[0] = 99;

            bytes[2] === 99
                && bytes[3] === 20
                && view.length === 4
                && view.byteOffset === 2
                && view.buffer === buffer
                && bytes.subarray(-4)[0] === 30
                && typeof Uint8Array.prototype.set === "function"
                && typeof Uint8Array.prototype.subarray === "function";
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn typed_array_set_converts_values_and_supports_offsets() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var words = new Uint32Array(4);
            words.set([1, -1, 4294967298], 1);

            var floats = new Float32Array(3);
            floats.set([1.5, 2.25]);

            var doubles = new Float64Array(2);
            doubles.set([Math.PI, -2.5]);

            words[0] === 0
                && words[1] === 1
                && words[2] === 4294967295
                && words[3] === 2
                && floats[0] === 1.5
                && floats[1] === 2.25
                && doubles[0] === Math.PI
                && doubles[1] === -2.5;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn typed_array_set_handles_overlapping_source_and_destination() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var bytes = new Uint8Array([1, 2, 3, 4, 5]);
            bytes.set(bytes.subarray(0, 4), 1);

            bytes[0] === 1
                && bytes[1] === 1
                && bytes[2] === 2
                && bytes[3] === 3
                && bytes[4] === 4;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }

    #[test]
    fn typed_array_set_rejects_invalid_ranges_and_subarray_clamps() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var words = new Uint32Array([10, 20, 30]);
            var empty = words.subarray(3, 1);
            var tail = words.subarray(-2);

            empty.length === 0
                && tail.length === 2
                && tail[0] === 20
                && tail[1] === 30;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));

        assert!(
            runtime
                .evaluate("var a = new Uint8Array(2); a.set([1, 2, 3])")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("var a = new Uint8Array(2); a.set([1], -1)")
                .is_err()
        );
        assert!(
            runtime
                .evaluate("var a = new Uint8Array(2); a.set(5)")
                .is_err()
        );
    }
}

#[cfg(test)]
mod string_case_conversion_tests {

    use super::{Runtime, Value};

    #[test]
    fn string_case_conversion_methods_are_available() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                "Katz Browser".toLowerCase() === "katz browser"
                    && "katz browser".toUpperCase() === "KATZ BROWSER"
                    && "ÄÖÜ".toLowerCase() === "äöü"
                    && "äöü".toUpperCase() === "ÄÖÜ"
                    && "MiXeD".toLowerCase().toUpperCase() === "MIXED";
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod object_define_properties_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn defines_multiple_data_properties_and_returns_the_target() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var target = {};
                var descriptors = {
                    alpha: {
                        value: 10,
                        writable: true,
                        enumerable: true,
                        configurable: true
                    },
                    beta: {
                        value: 20,
                        writable: true,
                        enumerable: true,
                        configurable: true
                    }
                };

                var returned = Object.defineProperties(target, descriptors);

                typeof Object.defineProperties === "function"
                    && ("defineProperties" in Object)
                    && returned === target
                    && target.alpha === 10
                    && target.beta === 20
                    && Object.keys(target).length === 2;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn defines_accessor_and_data_properties_together() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var target = { stored: 5 };
                var backing = 3;

                Object.defineProperties(target, {
                    value: {
                        get: function() { return this.stored + backing; },
                        set: function(next) { this.stored = next; },
                        enumerable: true,
                        configurable: true
                    },
                    fixed: {
                        value: 7,
                        writable: true,
                        enumerable: true,
                        configurable: true
                    }
                });

                target.value = 9;
                target.value === 12
                    && target.fixed === 7
                    && Object.keys(target).length === 3;
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn validates_all_descriptors_before_defining_target_properties() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var target = {};

                try {
                    Object.defineProperties(target, {
                        first: {
                            value: 1,
                            writable: true,
                            enumerable: true,
                            configurable: true
                        },
                        invalid: 3
                    });
                } catch (error) {}

                !("first" in target)
                    && !("invalid" in target);
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn rejects_non_object_targets_and_descriptor_maps() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("Object.defineProperties(1, {})"),
            Err(JsError::Type(_))
        ));

        assert!(matches!(
            runtime.evaluate("Object.defineProperties({}, 1)"),
            Err(JsError::Type(_))
        ));
    }
}

#[cfg(test)]
mod non_enumerable_data_descriptor_tests {
    use super::{JsError, Runtime, Value};

    #[test]
    fn ordinary_object_data_descriptors_respect_enumerability() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var item = {};

                Object.defineProperty(item, "hidden", {
                    value: 11,
                    writable: true,
                    configurable: true,
                    enumerable: false
                });

                Object.defineProperties(item, {
                    visible: {
                        value: 22,
                        writable: true,
                        configurable: true,
                        enumerable: true
                    }
                });

                var count = 0;
                for (var key in item) {
                    count++;
                }

                var descriptor =
                    Object.getOwnPropertyDescriptor(item, "hidden");

                item.hidden === 11
                    && item.visible === 22
                    && descriptor.enumerable === false
                    && item.propertyIsEnumerable("hidden") === false
                    && item.propertyIsEnumerable("visible") === true
                    && Object.keys(item).length === 1
                    && Object.getOwnPropertyNames(item).length === 2
                    && count === 1
                    && delete item.hidden
                    && !("hidden" in item);
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn array_named_expandos_can_be_non_enumerable() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var array = [];

                Object.defineProperties(array, {
                    Kh: {
                        value: 0,
                        writable: true,
                        configurable: true,
                        enumerable: false
                    },
                    visible: {
                        value: 1,
                        writable: true,
                        configurable: true,
                        enumerable: true
                    }
                });

                var count = 0;
                for (var key in array) {
                    count++;
                }

                var descriptor =
                    Object.getOwnPropertyDescriptor(array, "Kh");

                array.Kh === 0
                    && array.visible === 1
                    && descriptor.enumerable === false
                    && Object.prototype.propertyIsEnumerable.call(array, "Kh") === false
                    && Object.keys(array).length === 1
                    && Object.getOwnPropertyNames(array).length === 3
                    && count === 1
                    && delete array.Kh
                    && !("Kh" in array);
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn unsupported_writable_and_configurable_false_remain_rejected() {
        let mut runtime = Runtime::new();

        assert!(matches!(
            runtime.evaluate("Object.defineProperty({}, 'x', { value: 1, writable: false })"),
            Err(JsError::Unsupported(_))
        ));

        assert!(matches!(
            runtime.evaluate("Object.defineProperty({}, 'x', { value: 1, configurable: false })"),
            Err(JsError::Unsupported(_))
        ));
    }
}

#[cfg(test)]
mod callable_non_enumerable_descriptor_tests {
    use super::{Runtime, Value};

    #[test]
    fn interpreted_and_native_functions_respect_non_enumerable_properties() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            function interpreted() {}

            Object.defineProperties(interpreted, {
                hidden: {
                    value: 11,
                    writable: true,
                    configurable: true,
                    enumerable: false
                },
                visible: {
                    value: 12,
                    writable: true,
                    configurable: true,
                    enumerable: true
                }
            });

            Object.defineProperties(Array, {
                hidden: {
                    value: 21,
                    writable: true,
                    configurable: true,
                    enumerable: false
                },
                visible: {
                    value: 22,
                    writable: true,
                    configurable: true,
                    enumerable: true
                }
            });

            interpreted.hidden = 13;
            Array.hidden = 23;

            var interpretedCount = 0;
            for (var key in interpreted) {
                interpretedCount++;
            }

            var nativeCount = 0;
            for (var key in Array) {
                nativeCount++;
            }

            var interpretedDescriptor =
                Object.getOwnPropertyDescriptor(interpreted, "hidden");
            var nativeDescriptor =
                Object.getOwnPropertyDescriptor(Array, "hidden");

            var checks =
                interpreted.hidden === 13
                && Array.hidden === 23
                && interpretedDescriptor.enumerable === false
                && nativeDescriptor.enumerable === false
                && Object.prototype.propertyIsEnumerable.call(interpreted, "hidden") === false
                && Object.prototype.propertyIsEnumerable.call(Array, "hidden") === false
                && Object.keys(interpreted).length === 1
                && Object.keys(Array).length === 1
                && interpretedCount === 1
                && nativeCount === 1
                && Object.getOwnPropertyNames(interpreted).indexOf("hidden") !== -1
                && Object.getOwnPropertyNames(Array).indexOf("hidden") !== -1;

            var deleted =
                delete interpreted.hidden
                && delete Array.hidden
                && !("hidden" in interpreted)
                && !("hidden" in Array);

            interpreted.hidden = 31;
            Array.hidden = 32;

            checks
                && deleted
                && Object.keys(interpreted).indexOf("hidden") !== -1
                && Object.keys(Array).indexOf("hidden") !== -1;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod object_freeze_tests {
    use super::{Runtime, Value};

    #[test]
    fn object_freeze_is_shallow_and_blocks_mutation() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"
            var nested = { value: 9 };
            var object = { value: 1, nested: nested };

            var same = Object.freeze(object) === object;
            var frozen = Object.isFrozen(object);
            var primitiveFrozen = Object.isFrozen(7)
                && Object.isFrozen(undefined)
                && Object.freeze(7) === 7;
            var shallow = !Object.isFrozen(nested);

            var descriptor =
                Object.getOwnPropertyDescriptor(object, "value");

            var writeBlocked = false;
            try { object.value = 2; } catch (error) { writeBlocked = true; }

            var defineBlocked = false;
            try {
                Object.defineProperty(object, "other", { value: 3 });
            } catch (error) { defineBlocked = true; }

            same
                && frozen
                && primitiveFrozen
                && shallow
                && object.value === 1
                && descriptor.writable === false
                && descriptor.configurable === false
                && writeBlocked
                && defineBlocked
                && delete object.value === false
                && Object.isFrozen(object);
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn frozen_arrays_reject_index_length_and_native_mutation() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"
            var array = [1, 2];
            Object.freeze(array);

            var writeBlocked = false;
            try { array[0] = 4; } catch (error) { writeBlocked = true; }

            var lengthBlocked = false;
            try { array.length = 4; } catch (error) { lengthBlocked = true; }

            var pushBlocked = false;
            try { array.push(3); } catch (error) { pushBlocked = true; }

            var popBlocked = false;
            try { array.pop(); } catch (error) { popBlocked = true; }

            var shiftBlocked = false;
            try { array.shift(); } catch (error) { shiftBlocked = true; }

            writeBlocked
                && lengthBlocked
                && pushBlocked
                && popBlocked
                && shiftBlocked
                && Object.isFrozen(array)
                && array.length === 2
                && array[0] === 1
                && array[1] === 2
                && delete array[0] === false;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn interpreted_and_native_functions_can_be_frozen() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"
            function handler() {}
            handler.extra = 1;
            Object.freeze(handler);

            var functionWriteBlocked = false;
            try { handler.extra = 2; }
            catch (error) { functionWriteBlocked = true; }

            Array.extra = 3;
            Object.freeze(Array);

            var nativeWriteBlocked = false;
            try { Array.extra = 4; }
            catch (error) { nativeWriteBlocked = true; }

            functionWriteBlocked
                && nativeWriteBlocked
                && Object.isFrozen(handler)
                && Object.isFrozen(Array)
                && handler.extra === 1
                && Array.extra === 3
                && Object.getOwnPropertyDescriptor(handler, "extra").writable === false
                && Object.getOwnPropertyDescriptor(Array, "extra").configurable === false
                && Object.freeze(handler) === handler;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod object_is_extensible_tests {
    use super::{Runtime, Value};

    #[test]
    fn extensibility_reflects_objects_arrays_and_functions() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            var object = {};
            var array = [];
            function handler() {}

            var ordinary = Object.isExtensible(object)
                && Object.isExtensible(array)
                && Object.isExtensible(handler)
                && Object.isExtensible(Array)
                && Object.isExtensible(Object.create(null));

            Object.freeze(object);
            Object.freeze(array);
            Object.freeze(handler);
            Object.freeze(Array);

            var frozen = !Object.isExtensible(object)
                && !Object.isExtensible(array)
                && !Object.isExtensible(handler)
                && !Object.isExtensible(Array);

            ordinary && frozen;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn primitives_are_not_extensible() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            !Object.isExtensible(undefined)
                && !Object.isExtensible(null)
                && !Object.isExtensible(false)
                && !Object.isExtensible(42)
                && !Object.isExtensible("text")
                && typeof Object.isExtensible === "function"
                && Object.isExtensible.length === 1
                && ("isExtensible" in Object);
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod object_set_prototype_of_tests {
    use super::{Runtime, Value};

    #[test]
    fn changes_prototype_and_preserves_inherited_lookup() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            var first = { inherited: 10 };
            var second = { inherited: 20 };
            var child = { own: 1 };

            var returned = Object.setPrototypeOf(child, first);
            var firstValue = child.inherited;

            Object.setPrototypeOf(child, second);

            returned === child
                && firstValue === 10
                && child.inherited === 20
                && child.own === 1
                && Object.isExtensible(child)
                && ("setPrototypeOf" in Object)
                && Object.setPrototypeOf.length === 2;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn accepts_null_and_same_prototype_on_frozen_objects() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            var prototype = { marker: true };
            var child = Object.create(prototype);
            Object.freeze(child);

            var same = Object.setPrototypeOf(child, prototype) === child;
            var nullTarget = Object.setPrototypeOf({}, null);

            same
                && nullTarget.marker === undefined
                && Object.isFrozen(child)
                && !Object.isExtensible(child);
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn rejects_cycles_invalid_prototypes_and_frozen_changes() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
            var first = {};
            var second = {};
            Object.setPrototypeOf(first, second);

            var cycleRejected = false;
            try {
                Object.setPrototypeOf(second, first);
            } catch (error) {
                cycleRejected = true;
            }

            var invalidPrototypeRejected = false;
            try {
                Object.setPrototypeOf({}, 42);
            } catch (error) {
                invalidPrototypeRejected = true;
            }

            var primitiveTargetRejected = false;
            try {
                Object.setPrototypeOf(42, null);
            } catch (error) {
                primitiveTargetRejected = true;
            }

            var frozen = Object.freeze({});
            var frozenChangeRejected = false;
            try {
                Object.setPrototypeOf(frozen, null);
            } catch (error) {
                frozenChangeRejected = true;
            }

            cycleRejected
                && invalidPrototypeRejected
                && primitiveTargetRejected
                && frozenChangeRejected
                && Object.isFrozen(frozen)
                && first !== second;
            "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod object_set_prototype_of_objectlike_tests {
    use super::{
        FunctionValue, JsError, ObjectValue, Runtime, Value, get_property, has_property,
        object_prototype, object_set_prototype_of, uint8_array_from_arguments,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, HashSet};
    use std::rc::Rc;

    fn prototype_with_value() -> Value {
        Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::from([("inheritedValue".to_owned(), Value::Number(42.0))]),
            accessors: HashMap::new(),
            prototype: None,
            frozen: Cell::new(false),
            non_enumerable: HashSet::new(),
        })))
    }

    fn interpreted_function() -> Value {
        Value::Function(Rc::new(FunctionValue::new(
            "example".to_owned(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            prototype_with_value(),
        )))
    }

    fn assert_inherits_from_assigned_prototype(target: Value) {
        let prototype = prototype_with_value();

        object_set_prototype_of(&[target.clone(), prototype.clone()]).unwrap();

        assert_eq!(
            get_property(&target, "inheritedValue").unwrap(),
            Value::Number(42.0)
        );
        assert!(has_property(&target, "inheritedValue").unwrap());
        assert_eq!(object_prototype(&target), Some(prototype));
    }

    #[test]
    fn arrays_functions_and_native_functions_follow_assigned_prototypes() {
        let array = Value::array(Vec::new()).unwrap();
        let function = interpreted_function();
        let native_function = Value::native_function("exampleNative", |_| Ok(Value::Undefined));

        assert_inherits_from_assigned_prototype(array);
        assert_inherits_from_assigned_prototype(function);
        assert_inherits_from_assigned_prototype(native_function);
    }

    #[test]
    fn function_internal_prototype_does_not_replace_constructor_prototype() {
        let function = interpreted_function();
        let constructor_prototype = get_property(&function, "prototype").unwrap();
        let assigned_prototype = prototype_with_value();

        object_set_prototype_of(&[function.clone(), assigned_prototype.clone()]).unwrap();

        assert_eq!(
            get_property(&function, "prototype").unwrap(),
            constructor_prototype
        );
        assert_eq!(object_prototype(&function), Some(assigned_prototype));
    }

    #[test]
    fn typed_array_instance_prototype_is_independent_of_constructor_prototype() {
        let constructor_prototype = prototype_with_value();
        let constructor_prototype_cell = Rc::new(RefCell::new(constructor_prototype.clone()));
        let typed_array =
            uint8_array_from_arguments(&[], constructor_prototype_cell.clone(), None).unwrap();
        let assigned_prototype = prototype_with_value();

        object_set_prototype_of(&[typed_array.clone(), assigned_prototype.clone()]).unwrap();

        assert_eq!(
            get_property(&typed_array, "inheritedValue").unwrap(),
            Value::Number(42.0)
        );
        assert!(has_property(&typed_array, "inheritedValue").unwrap());
        assert_eq!(object_prototype(&typed_array), Some(assigned_prototype));
        assert_eq!(
            constructor_prototype_cell.borrow().clone(),
            constructor_prototype
        );
    }

    #[test]
    fn prototype_cycle_detection_crosses_object_like_types() {
        let array = Value::array(Vec::new()).unwrap();
        let function = interpreted_function();

        object_set_prototype_of(&[array.clone(), function.clone()]).unwrap();

        assert!(object_set_prototype_of(&[function, array]).is_err());
    }

    #[test]
    fn json_parse_and_stringify_round_trip_nested_data() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(r#"JSON.stringify(JSON.parse('{"enabled":true,"items":[1,null,"x"]}'))"#)
            .unwrap();

        assert_eq!(
            value,
            Value::String(r#"{"enabled":true,"items":[1,null,"x"]}"#.to_owned())
        );
    }

    #[test]
    fn json_parse_arrays_inherit_array_prototype() {
        let mut runtime = Runtime::new();
        let value = runtime.evaluate("JSON.parse('[1,2]').indexOf(2)").unwrap();
        assert_eq!(value, Value::Number(1.0));
    }

    #[test]
    fn json_stringify_omits_unsupported_object_values_and_nulls_array_values() {
        let mut runtime = Runtime::new();
        let object = runtime
            .evaluate("JSON.stringify({ hidden: undefined, method: function() {} })")
            .unwrap();
        assert_eq!(object, Value::String("{}".to_owned()));

        let array = runtime
            .evaluate("JSON.stringify([undefined, function() {}, NaN, Infinity])")
            .unwrap();
        assert_eq!(array, Value::String("[null,null,null,null]".to_owned()));

        let top_level = runtime.evaluate("JSON.stringify(undefined)").unwrap();
        assert_eq!(top_level, Value::Undefined);
    }

    #[test]
    fn json_stringify_supports_replacer_and_pretty_spacing() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                "JSON.stringify({a:1,b:2}, function(key, value) { if (key === 'b') return undefined; return value; }, 2)",
            )
            .unwrap();

        assert_eq!(value, Value::String("{\n  \"a\": 1\n}".to_owned()));
    }

    #[test]
    fn json_stringify_rejects_circular_references() {
        let mut runtime = Runtime::new();
        let result =
            runtime.evaluate("const cyclic = {}; cyclic.self = cyclic; JSON.stringify(cyclic)");
        assert!(matches!(result, Err(JsError::Type(_))));
    }

    #[test]
    fn json_parse_reports_invalid_json_as_syntax_error() {
        let mut runtime = Runtime::new();
        let result = runtime.evaluate("JSON.parse('{')");
        assert!(matches!(result, Err(JsError::Syntax(_))));
    }
}

#[cfg(test)]
mod native_set_regression_tests {
    use super::*;

    fn plain_object() -> Value {
        Value::Object(Rc::new(RefCell::new(ObjectValue {
            properties: HashMap::new(),
            accessors: HashMap::new(),
            prototype: None,
            frozen: std::cell::Cell::new(false),
            non_enumerable: HashSet::new(),
        })))
    }

    fn set_host(value: &Value) -> &SetHostObject {
        let Value::HostObject(host) = value else {
            panic!("expected Set host object");
        };
        host.as_any()
            .downcast_ref::<SetHostObject>()
            .expect("expected SetHostObject")
    }

    #[test]
    fn set_constructor_uses_same_value_zero_and_preserves_insertion_order() {
        let object = plain_object();
        let other_object = plain_object();
        let input = Value::array(vec![
            Value::Number(f64::NAN),
            Value::Number(f64::NAN),
            Value::Number(0.0),
            Value::Number(-0.0),
            object.clone(),
            object.clone(),
            other_object.clone(),
            Value::Undefined,
            Value::Null,
        ])
        .unwrap();

        let set = set_from_constructor_arguments(&[input], Value::Null).unwrap();
        let host = set_host(&set);

        assert_eq!(host.get("size").unwrap(), Value::Number(6.0));
        assert!(host.has(&Value::Number(f64::NAN)));
        assert!(host.has(&Value::Number(-0.0)));
        assert!(host.has(&object));
        assert!(host.has(&other_object));

        let values = host.iterable_values().unwrap().unwrap();
        assert!(matches!(values[0], Value::Number(number) if number.is_nan()));
        assert_eq!(values[1], Value::Number(0.0));
        assert_eq!(values[2], object);
        assert_eq!(values[3], other_object);
        assert_eq!(values[4], Value::Undefined);
        assert_eq!(values[5], Value::Null);
    }

    #[test]
    fn set_add_has_delete_and_clear_work() {
        let set = set_from_constructor_arguments(&[], Value::Null).unwrap();
        let host = set_host(&set);

        host.add(Value::String("alpha".to_owned())).unwrap();
        host.add(Value::String("alpha".to_owned())).unwrap();
        host.add(Value::String("beta".to_owned())).unwrap();

        assert_eq!(host.get("size").unwrap(), Value::Number(2.0));
        assert!(host.has(&Value::String("alpha".to_owned())));
        assert!(host.delete_value(&Value::String("alpha".to_owned())));
        assert!(!host.has(&Value::String("alpha".to_owned())));
        assert_eq!(host.get("size").unwrap(), Value::Number(1.0));

        host.clear_values();
        assert_eq!(host.get("size").unwrap(), Value::Number(0.0));
    }

    #[test]
    fn set_constructor_accepts_strings_and_existing_sets() {
        let set = set_from_constructor_arguments(&[Value::String("abaca".to_owned())], Value::Null)
            .unwrap();
        let values = set_host(&set).iterable_values().unwrap().unwrap();

        assert_eq!(
            values,
            vec![
                Value::String("a".to_owned()),
                Value::String("b".to_owned()),
                Value::String("c".to_owned()),
            ]
        );

        let copied = set_from_constructor_arguments(&[set], Value::Null).unwrap();
        assert_eq!(
            set_host(&copied).iterable_values().unwrap().unwrap(),
            values
        );
    }
}

#[cfg(test)]
mod native_map_weakmap_regression_tests {
    use super::*;

    #[test]
    fn map_supports_mutation_identity_size_and_iteration() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "var m = new Map(); var k = {}; \
                 m.set(k, 7); m.set('x', 2); m.set(k, 9); \
                 var sum = 0; \
                 m.forEach(function(v, key, owner) { \
                     if (owner === m) sum = sum + v; \
                 }); \
                 m.size === 2 && m.get(k) === 9 && m.has('x') && sum === 11"
                )
                .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            runtime.evaluate("m.delete('x') && m.size === 1").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            runtime.evaluate("m.clear(); m.size === 0").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn map_constructor_accepts_entry_arrays_and_map_iterables() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "var original = new Map([['a', 1], ['b', 2], ['a', 3]]); \
                 var copy = new Map(original); \
                 original.size === 2 && copy.get('a') === 3 && copy.get('b') === 2"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn weak_map_supports_object_keys_and_rejects_primitive_keys() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "var w = new WeakMap(); var key = {}; \
                 w.set(key, 42); w.get(key) === 42 && w.has(key)"
                )
                .unwrap(),
            Value::Boolean(true)
        );
        assert!(runtime.evaluate("w.set('primitive', 1)").is_err());
        assert_eq!(
            runtime
                .evaluate("w.get(1) === undefined && !w.has(1) && !w.delete(1)")
                .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            runtime.evaluate("w.delete(key) && !w.has(key)").unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn weak_map_constructor_accepts_object_key_entries() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "var key = {}; var w = new WeakMap([[key, 'value']]); \
                 w.get(key) === 'value'"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn set_for_each_passes_value_key_receiver_and_this_arg() {
        let mut runtime = Runtime::new();
        assert_eq!(
            runtime
                .evaluate(
                    "var s = new Set([1, 2]); var sum = 0; var receiver = {}; \
                 s.forEach(function(v, k, owner) { \
                     if (this === receiver && v === k && owner === s) sum += v; \
                 }, receiver); \
                 sum === 3"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }
}

#[cfg(test)]
mod string_match_regression_tests {
    use super::*;

    #[test]
    fn string_match_supports_string_patterns_and_no_match() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                var found = "KatzBrowser".match("Browser");
                found.length === 1 &&
                found[0] === "Browser" &&
                "KatzBrowser".match("Trident") === null
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn string_match_returns_capture_groups_index_and_input() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                var result = "x12yz".match(/([0-9]+)(y)?/);
                result.length === 3 &&
                result[0] === "12y" &&
                result[1] === "12" &&
                result[2] === "y" &&
                result.index === 1 &&
                result.input === "x12yz"
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn string_match_global_returns_full_matches_and_resets_last_index() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                var re = /[0-9]+/g;
                re.lastIndex = 4;
                var result = "a12b345c".match(re);
                result.length === 2 &&
                result[0] === "12" &&
                result[1] === "345" &&
                re.lastIndex === 0
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn string_match_global_returns_null_when_no_match() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                var re = /[0-9]+/g;
                var result = "no digits".match(re);
                result === null && re.lastIndex === 0
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn string_prototype_match_supports_generic_receivers() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    r#"
                var result = String.prototype.match.call(42, /2/);
                result[0] === "2" && result.index === 1
                "#
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }
}

#[cfg(test)]
mod uri_global_regression_tests {
    use super::*;

    #[test]
    fn encode_uri_preserves_uri_delimiters_and_encodes_utf8() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(r#"encodeURI("a b/☃?x=1&y=2#frag")"#)
                .unwrap(),
            Value::String("a%20b/%E2%98%83?x=1&y=2#frag".to_owned())
        );
    }

    #[test]
    fn encode_uri_component_escapes_uri_delimiters() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(r#"encodeURIComponent("a b/☃?x=1&y=2#frag")"#)
                .unwrap(),
            Value::String("a%20b%2F%E2%98%83%3Fx%3D1%26y%3D2%23frag".to_owned())
        );

        assert_eq!(
            runtime
                .evaluate(r#"encodeURIComponent("!'()*-_.~")"#)
                .unwrap(),
            Value::String("!'()*-_.~".to_owned())
        );
    }

    #[test]
    fn decode_uri_preserves_escaped_reserved_characters() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(r#"decodeURI("https://example.test/a%20b%2Fc%3Fd%23e%3Bx")"#)
                .unwrap(),
            Value::String("https://example.test/a b%2Fc%3Fd%23e%3Bx".to_owned())
        );

        assert_eq!(
            runtime
                .evaluate(r#"decodeURI("%3B%2F%3F%3A%40%26%3D%2B%24%2C%23")"#)
                .unwrap(),
            Value::String("%3B%2F%3F%3A%40%26%3D%2B%24%2C%23".to_owned())
        );
    }

    #[test]
    fn decode_uri_component_decodes_reserved_characters_and_utf8() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(r#"decodeURIComponent("a%20b%2Fc%3Fd%23%E2%98%83")"#)
                .unwrap(),
            Value::String("a b/c?d#☃".to_owned())
        );
    }

    #[test]
    fn uri_globals_convert_missing_and_null_arguments_to_strings() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("encodeURI()").unwrap(),
            Value::String("undefined".to_owned())
        );

        assert_eq!(
            runtime.evaluate("decodeURIComponent(null)").unwrap(),
            Value::String("null".to_owned())
        );
    }

    #[test]
    fn uri_decode_rejects_malformed_escapes_and_invalid_utf8() {
        for source in [
            "decodeURI('%')",
            "decodeURIComponent('%2')",
            "decodeURI('%GG')",
            "decodeURIComponent('%C3%28')",
        ] {
            let mut runtime = Runtime::new();
            let error = runtime.evaluate(source).unwrap_err();

            let JsError::Thrown(value) = error else {
                panic!("{source} should throw a URIError object");
            };

            assert_eq!(
                value.get_own_property("name"),
                Some(Value::String("URIError".to_owned())),
                "{source}"
            );
            assert_eq!(
                value.get_own_property("message"),
                Some(Value::String("URI malformed".to_owned())),
                "{source}"
            );
        }
    }
}

#[cfg(test)]
mod regexp_prototype_regression_tests {
    use super::{Runtime, Value};

    #[test]
    fn constructor_and_literal_instances_inherit_regexp_prototype() {
        let mut runtime = Runtime::new();
        let value = runtime
            .evaluate(
                r#"
                var constructed = new RegExp("a");
                var called = RegExp("b");
                var literal = /c/;

                RegExp.prototype.constructor === RegExp &&
                RegExp.prototype.hasOwnProperty("test") &&
                RegExp.prototype.hasOwnProperty("exec") &&
                constructed instanceof RegExp &&
                called instanceof RegExp &&
                literal instanceof RegExp &&
                constructed.test("a") &&
                called.test("b") &&
                literal.exec("c")[0] === "c";
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }
}

#[cfg(test)]
mod array_prototype_regression_tests {
    use super::{Runtime, Value};

    #[test]
    fn literals_and_array_constructors_inherit_runtime_array_prototype() {
        let mut runtime = Runtime::new();

        let result = runtime
            .evaluate(
                r#"
            var key = {
                h: "customIterator",
                toString: function() { return this.h; }
            };

            Object.defineProperty(Array.prototype, key, {
                value: function() { return 73; },
                writable: true,
                configurable: true
            });

            var literal = [];
            var called = Array(2);
            var constructed = new Array(3);

            Object.getPrototypeOf(literal) === Array.prototype
                && Object.getPrototypeOf(called) === Array.prototype
                && Object.getPrototypeOf(constructed) === Array.prototype
                && (key in literal)
                && (key in called)
                && (key in constructed)
                && literal.customIterator() === 73
                && called.customIterator() === 73
                && constructed.customIterator() === 73
                && called.length === 2
                && constructed.length === 3;
            "#,
            )
            .unwrap();

        assert_eq!(result, Value::Boolean(true));
    }
}

#[cfg(test)]
mod array_join_regression_tests {

    use super::{Runtime, Value};

    #[test]
    fn join_handles_separators_nullish_values_and_sparse_holes() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var values = [1, null, undefined, 4];
                var sparse = [1, 2, 3];
                delete sparse[1];

                values.join() === "1,,,4" &&
                values.join("|") === "1|||4" &&
                values.join(null) === "1nullnullnull4" &&
                sparse.join("-") === "1--3" &&
                [].join() === "";
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn join_supports_generic_array_like_receivers() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var join = [].join;
                var arrayLike = {
                    0: "alpha",
                    1: "beta",
                    length: "2"
                };

                join.call(arrayLike, ":") === "alpha:beta" &&
                join.call({0: "only", length: 1}) === "only";
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn join_handles_nested_and_circular_arrays() {
        let mut runtime = Runtime::new();

        let value = runtime
            .evaluate(
                r#"
                var nested = [[1, 2], [3, 4]];
                var circular = [];
                circular.push(circular);

                nested.join("|") === "1,2|3,4" &&
                circular.join() === "";
                "#,
            )
            .unwrap();

        assert_eq!(value, Value::Boolean(true));
    }

    #[test]
    fn join_rejects_nullish_receivers_and_excessive_lengths() {
        let mut runtime = Runtime::new();

        assert!(
            runtime
                .evaluate("var join = [].join; join.call(null);")
                .is_err()
        );

        assert!(runtime.evaluate("join.call({length: 1000001});").is_err());
    }
}

#[cfg(test)]
mod string_character_method_tests {
    use super::*;

    #[test]
    fn string_char_at_handles_default_fractional_and_out_of_range_indices() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("'hello'.charAt()").unwrap(),
            Value::String("h".into())
        );
        assert_eq!(
            runtime.evaluate("'hello'.charAt(2.9)").unwrap(),
            Value::String("l".into())
        );
        assert_eq!(
            runtime.evaluate("'hello'.charAt(-1)").unwrap(),
            Value::String(String::new())
        );
        assert_eq!(
            runtime.evaluate("'hello'.charAt(99)").unwrap(),
            Value::String(String::new())
        );
    }

    #[test]
    fn string_char_code_at_returns_character_codes_and_nan_out_of_range() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("'ABC'.charCodeAt(0)").unwrap(),
            Value::Number(65.0)
        );
        assert_eq!(
            runtime.evaluate("'AΩ'.charCodeAt(1)").unwrap(),
            Value::Number(937.0)
        );
        assert_eq!(
            runtime.evaluate("'ABC'.charCodeAt(1.9)").unwrap(),
            Value::Number(66.0)
        );
        assert_eq!(
            runtime
                .evaluate("'ABC'.charCodeAt(-1) !== 'ABC'.charCodeAt(-1)")
                .unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            runtime
                .evaluate("'ABC'.charCodeAt(99) !== 'ABC'.charCodeAt(99)")
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn string_character_methods_expose_standard_function_lengths() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("'x'.charAt.length === 1 && 'x'.charCodeAt.length === 1")
                .unwrap(),
            Value::Boolean(true)
        );
    }
}

#[cfg(test)]
mod dynamic_function_constructor_tests {
    use super::*;

    #[test]
    fn function_constructor_parses_and_executes_dynamic_bodies() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate("var add = Function('a', 'b', 'return a + b'); add(4, 5)")
                .unwrap(),
            Value::Number(9.0)
        );
    }

    #[test]
    fn function_constructor_accepts_new_and_exposes_prototype_chain() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    "var dynamic = new Function('return 1'); \
                     dynamic() === 1 && \
                     dynamic instanceof Function && \
                     dynamic.constructor === Function && \
                     Object.getPrototypeOf(dynamic) === Function.prototype"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn function_constructor_does_not_capture_caller_lexical_bindings() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    "function make() { \
                         let secret = 7; \
                         return Function('return typeof secret'); \
                     } \
                     var dynamic = make(); \
                     dynamic()"
                )
                .unwrap(),
            Value::String("undefined".into())
        );
    }

    #[test]
    fn function_constructor_can_read_global_bindings() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    "var globalValue = 23; \
                     var dynamic = Function('return globalValue'); \
                     dynamic()"
                )
                .unwrap(),
            Value::Number(23.0)
        );
    }

    #[test]
    fn function_prototype_call_apply_and_bind_work() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    "var fn = Function('a', 'return a + 1'); \
                     var called = fn.call(null, 4); \
                     var applied = fn.apply(null, [5]); \
                     var bound = fn.bind(null, 6); \
                     called === 5 && applied === 6 && bound() === 7"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn function_prototype_methods_can_be_called_generically() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime
                .evaluate(
                    "var fn = Function('return 12'); \
                     Function.prototype.call.call(fn, null) === 12"
                )
                .unwrap(),
            Value::Boolean(true)
        );
    }

    #[test]
    fn function_constructor_exposes_standard_length() {
        let mut runtime = Runtime::new();

        assert_eq!(
            runtime.evaluate("Function.length").unwrap(),
            Value::Number(1.0)
        );
    }

    #[test]
    fn function_constructor_rejects_invalid_function_source() {
        let mut runtime = Runtime::new();

        assert!(runtime.evaluate("Function('a b', 'return a')").is_err());
    }
}
