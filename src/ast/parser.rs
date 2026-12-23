//! Tree-sitter parsing and symbol extraction.
//!
//! Each supported language has a symbol query whose patterns capture a
//! definition node (`@function`, `@class`, ...) and its `@name`. Parsing never
//! fails on syntactically broken input: tree-sitter recovers with `ERROR`
//! nodes, and we report `has_errors` instead of bailing out.

use std::cell::Cell;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Parser, Query, QueryCursor, QueryCursorOptions};

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error(
        "unsupported language for file: {0}; without symbols, use read_lines, \
         read_file_pruned, replace_text or replace_lines"
    )]
    UnsupportedLanguage(String),
    #[error("failed to load grammar: {0}")]
    Grammar(#[from] tree_sitter::LanguageError),
    #[error("invalid symbol query for {lang}: {message}")]
    Query { lang: &'static str, message: String },
    #[error("tree-sitter returned no tree")]
    NoTree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
    C,
    Cpp,
    Java,
    CSharp,
    GdScript,
    Ruby,
    Lua,
    Php,
    Kotlin,
    Swift,
    Dart,
}

impl Lang {
    pub const ALL: [Lang; 17] = [
        Lang::Rust,
        Lang::Python,
        Lang::JavaScript,
        Lang::TypeScript,
        Lang::Tsx,
        Lang::Go,
        Lang::C,
        Lang::Cpp,
        Lang::Java,
        Lang::CSharp,
        Lang::GdScript,
        Lang::Ruby,
        Lang::Lua,
        Lang::Php,
        Lang::Kotlin,
        Lang::Swift,
        Lang::Dart,
    ];

    pub fn from_path(path: &Path) -> Option<Lang> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "rs" => Lang::Rust,
            "py" | "pyi" => Lang::Python,
            "js" | "jsx" | "mjs" | "cjs" => Lang::JavaScript,
            "ts" | "mts" | "cts" => Lang::TypeScript,
            "tsx" => Lang::Tsx,
            "go" => Lang::Go,
            // `parse_path` also tries C++ on a `.h` file that fails as C.
            "c" | "h" => Lang::C,
            "cc" | "cpp" | "cxx" | "c++" | "hh" | "hpp" | "hxx" | "h++" | "inl" | "ipp" | "tcc"
            | "tpp" => Lang::Cpp,
            "java" => Lang::Java,
            "cs" => Lang::CSharp,
            "gd" => Lang::GdScript,
            "lua" => Lang::Lua,
            "php" => Lang::Php,
            "kt" | "kts" => Lang::Kotlin,
            "swift" => Lang::Swift,
            "dart" => Lang::Dart,
            "rb" | "rbw" | "rake" | "gemspec" | "ru" | "jbuilder" | "thor" => Lang::Ruby,
            _ => return None,
        })
    }

    /// Position in [`Self::ALL`], for compact storage. A match rather than a
    /// search, so a new language cannot be left without a number.
    pub fn index(self) -> usize {
        match self {
            Lang::Rust => 0,
            Lang::Python => 1,
            Lang::JavaScript => 2,
            Lang::TypeScript => 3,
            Lang::Tsx => 4,
            Lang::Go => 5,
            Lang::C => 6,
            Lang::Cpp => 7,
            Lang::Java => 8,
            Lang::CSharp => 9,
            Lang::GdScript => 10,
            Lang::Ruby => 11,
            Lang::Lua => 12,
            Lang::Php => 13,
            Lang::Kotlin => 14,
            Lang::Swift => 15,
            Lang::Dart => 16,
        }
    }

    /// The language at `index` in [`Self::ALL`].
    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn name(self) -> &'static str {
        match self {
            Lang::Rust => "rust",
            Lang::Python => "python",
            Lang::JavaScript => "javascript",
            Lang::TypeScript => "typescript",
            Lang::Tsx => "tsx",
            Lang::Go => "go",
            Lang::C => "c",
            Lang::Cpp => "cpp",
            Lang::Java => "java",
            Lang::CSharp => "csharp",
            Lang::GdScript => "gdscript",
            Lang::Ruby => "ruby",
            Lang::Lua => "lua",
            Lang::Php => "php",
            Lang::Kotlin => "kotlin",
            Lang::Swift => "swift",
            Lang::Dart => "dart",
        }
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
            Lang::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::Go => tree_sitter_go::LANGUAGE.into(),
            Lang::C => tree_sitter_c::LANGUAGE.into(),
            Lang::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Lang::Java => tree_sitter_java::LANGUAGE.into(),
            Lang::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
            Lang::GdScript => tree_sitter_gdscript::LANGUAGE.into(),
            Lang::Ruby => tree_sitter_ruby::LANGUAGE.into(),
            Lang::Lua => tree_sitter_lua::LANGUAGE.into(),
            Lang::Php => tree_sitter_php::LANGUAGE_PHP.into(),
            Lang::Kotlin => tree_sitter_kotlin_ng::LANGUAGE.into(),
            Lang::Swift => tree_sitter_swift::LANGUAGE.into(),
            Lang::Dart => tree_sitter_dart::LANGUAGE.into(),
        }
    }

    fn query_source(self) -> String {
        match self {
            Lang::Rust => RUST_QUERY.to_string(),
            Lang::Python => PYTHON_QUERY.to_string(),
            Lang::JavaScript => format!("{JS_QUERY}\n{JS_FIELD_QUERY}"),
            Lang::TypeScript | Lang::Tsx => format!("{TS_EXTRA_QUERY}\n{JS_QUERY}"),
            Lang::Go => GO_QUERY.to_string(),
            Lang::C => format!("{C_FUNCTION_QUERY}\n{C_TYPE_QUERY}"),
            Lang::Cpp => format!("{CPP_QUERY}\n{C_FUNCTION_QUERY}\n{C_TYPE_QUERY}"),
            Lang::Java => JAVA_QUERY.to_string(),
            Lang::CSharp => CSHARP_QUERY.to_string(),
            Lang::GdScript => GDSCRIPT_QUERY.to_string(),
            Lang::Ruby => RUBY_QUERY.to_string(),
            Lang::Lua => LUA_QUERY.to_string(),
            Lang::Php => PHP_QUERY.to_string(),
            Lang::Kotlin => KOTLIN_QUERY.to_string(),
            Lang::Swift => SWIFT_QUERY.to_string(),
            Lang::Dart => DART_QUERY.to_string(),
        }
    }

    /// Compiled symbol query, built once per language.
    fn query(self) -> Result<&'static Query, ParseError> {
        static QUERIES: [OnceLock<Result<Query, String>>; Lang::ALL.len()] =
            [const { OnceLock::new() }; Lang::ALL.len()];
        let slot = &QUERIES[self.index()];
        slot.get_or_init(|| {
            Query::new(&self.grammar(), &self.query_source()).map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|message| ParseError::Query {
            lang: self.name(),
            message: message.clone(),
        })
    }
}

/// `class_name` names the file's own class but holds none of its members, so
/// it is left out. Signals have no kind of their own; their signature shows
/// `signal`.
const GDSCRIPT_QUERY: &str = r#"
(function_definition name: (_) @name) @function
(class_definition name: (_) @name) @class
(enum_definition name: (_) @name) @enum
(const_statement name: (_) @name) @constant
(signal_statement name: (_) @name) @function
(source (variable_statement name: (_) @name) @variable)
(source (export_variable_statement name: (_) @name) @variable)
(source (onready_variable_statement name: (_) @name) @variable)
(class_body (variable_statement name: (_) @name) @variable)
"#;

const DART_QUERY: &str = r#"
(class_declaration name: (identifier) @name) @class
(class_declaration (mixin_application_class (identifier) @name)) @class
(mixin_declaration name: (identifier) @name) @trait
(enum_declaration name: (identifier) @name) @enum
(extension_declaration name: (identifier) @name) @impl
(extension_type_declaration name: (identifier) @name) @type
(extension_type_declaration name: (extension_type_name (identifier) @name)) @type
(type_alias (type_identifier) @name) @type
(function_declaration signature: (function_signature name: (identifier) @name)) @function
(external_function_declaration signature: (function_signature name: (identifier) @name)) @function
(getter_declaration signature: (getter_signature name: (identifier) @name)) @function
(setter_declaration signature: (setter_signature name: (identifier) @name)) @function
(external_getter_declaration signature: (getter_signature name: (identifier) @name)) @function
(external_setter_declaration signature: (setter_signature name: (identifier) @name)) @function
(member_declaration (method_declaration signature: (method_signature [(function_signature name: (identifier) @name) (getter_signature name: (identifier) @name) (setter_signature name: (identifier) @name) (constructor_signature name: (identifier) @name) (factory_constructor_signature name: (identifier) @name)]))) @method
(member_declaration (declaration [(function_signature name: (identifier) @name) (getter_signature name: (identifier) @name) (setter_signature name: (identifier) @name) (constructor_signature name: (identifier) @name) (constant_constructor_signature name: (identifier) @name) (factory_constructor_signature name: (identifier) @name) (redirecting_factory_constructor_signature name: (identifier) @name)])) @method
(top_level_variable_declaration (initialized_identifier_list (initialized_identifier name: (identifier) @name) @variable))
(top_level_variable_declaration (static_final_declaration_list (static_final_declaration name: (identifier) @name) @variable))
(member_declaration (declaration (initialized_identifier_list (initialized_identifier name: (identifier) @name) @variable)))
(member_declaration (declaration (static_final_declaration_list (static_final_declaration name: (identifier) @name) @variable)))
(member_declaration (declaration (identifier_list (identifier) @name @variable)))
(enum_entry name: (identifier) @name) @constant
"#;

const SWIFT_QUERY: &str = r#"
(class_declaration name: (_) @name) @class
(protocol_declaration name: (type_identifier) @name) @interface
(function_declaration name: (simple_identifier) @name) @function
(protocol_function_declaration name: (simple_identifier) @name) @function
(init_declaration "init" @name) @function
(deinit_declaration "deinit" @name) @function
(subscript_declaration "subscript" @name) @function
(property_declaration name: (pattern bound_identifier: (simple_identifier) @name)) @variable
(typealias_declaration name: (type_identifier) @name) @type
"#;

const KOTLIN_QUERY: &str = r#"
(class_declaration name: (identifier) @name) @class
(object_declaration name: (identifier) @name) @class
(companion_object) @class
(function_declaration name: (identifier) @name) @function
(property_declaration (variable_declaration (identifier) @name)) @variable
(type_alias (identifier) @name) @type
"#;

const PHP_QUERY: &str = r#"
(namespace_definition name: (namespace_name) @name) @namespace
(function_definition name: (name) @name) @function
(class_declaration name: (name) @name) @class
(interface_declaration name: (name) @name) @interface
(trait_declaration name: (name) @name) @trait
(method_declaration name: (name) @name) @method
(property_declaration (property_element name: (variable_name) @name)) @variable
(const_declaration (const_element (name) @name)) @constant
"#;

const LUA_QUERY: &str = r#"
(function_declaration name: (identifier) @name) @function
(function_declaration name: [(dot_index_expression) (method_index_expression)] @name) @method
(assignment_statement (variable_list . (identifier) @name .) (expression_list . (function_definition) .)) @function
(assignment_statement (variable_list . (dot_index_expression) @name .) (expression_list . (function_definition) .)) @method
(field name: (identifier) @name value: (function_definition)) @method
(variable_declaration (assignment_statement (variable_list . (identifier) @name))) @variable
"#;

/// `class Foo::Bar` is named `Bar`, nested in no symbol. A constant assigned
/// in a method is an error in Ruby, so constants are taken anywhere. Methods
/// defined with `define_method` or made by `attr_accessor` are calls, not
/// definitions, and are left out.
const RUBY_QUERY: &str = r#"
(method name: (_) @name) @function
(singleton_method name: (_) @name) @function
(class name: (constant) @name) @class
(class name: (scope_resolution name: (_) @name)) @class
(module name: (constant) @name) @module
(module name: (scope_resolution name: (_) @name)) @module
(assignment left: (constant) @name) @constant
"#;

const RUST_QUERY: &str = r#"
(function_item name: (_) @name) @function
(function_signature_item name: (_) @name) @function
(struct_item name: (_) @name) @struct
(enum_item name: (_) @name) @enum
(union_item name: (_) @name) @struct
(trait_item name: (_) @name) @trait
(impl_item type: (_) @name) @impl
(mod_item name: (_) @name) @module
(const_item name: (_) @name) @constant
(static_item name: (_) @name) @constant
(type_item name: (_) @name) @type
(macro_definition name: (_) @name) @macro
"#;

const PYTHON_QUERY: &str = r#"
(function_definition name: (_) @name) @function
(class_definition name: (_) @name) @class
(module
  (expression_statement
    (assignment left: (identifier) @name)) @constant
  (#match? @name "^_*[A-Z][A-Z0-9_]*$"))
(module
  (expression_statement
    (assignment left: (identifier) @name)) @variable)
"#;

const JS_QUERY: &str = r#"
(function_declaration name: (_) @name) @function
(generator_function_declaration name: (_) @name) @function
(class_declaration name: (_) @name) @class
(method_definition name: (_) @name) @method
(lexical_declaration
  (variable_declarator
    name: (identifier) @name
    value: [(arrow_function) (function_expression)])) @function
(variable_declaration
  (variable_declarator
    name: (identifier) @name
    value: [(arrow_function) (function_expression)])) @function
; Top-level variables. One holding a function also matches a pattern above,
; which comes first and so wins.
(program
  (lexical_declaration kind: "const"
    (variable_declarator name: (identifier) @name)) @constant)
(program
  (export_statement
    declaration: (lexical_declaration kind: "const"
      (variable_declarator name: (identifier) @name)) @constant))
(program
  (lexical_declaration kind: "let"
    (variable_declarator name: (identifier) @name)) @variable)
(program
  (export_statement
    declaration: (lexical_declaration kind: "let"
      (variable_declarator name: (identifier) @name)) @variable))
(program
  (variable_declaration
    (variable_declarator name: (identifier) @name)) @variable)
(program
  (export_statement
    declaration: (variable_declaration
      (variable_declarator name: (identifier) @name)) @variable))
; `exports.f = function () {}` and `Foo.prototype.f = () => {}` at the top
; level. `module.exports = function () {}` names nothing.
(program
  (expression_statement
    (assignment_expression
      left: (member_expression property: (property_identifier) @name)
      right: [(arrow_function) (function_expression)])) @function
  (#not-eq? @name "exports"))
"#;

/// A class field holding a function, `handle = () => {}`. The TypeScript
/// grammar names the node differently, so each has its own pattern.
const JS_FIELD_QUERY: &str = r#"
(field_definition
  property: (property_identifier) @name
  value: [(arrow_function) (function_expression)]) @method
"#;

const TS_EXTRA_QUERY: &str = r#"
(interface_declaration name: (_) @name) @interface
(type_alias_declaration name: (_) @name) @type
(enum_declaration name: (_) @name) @enum
(abstract_class_declaration name: (_) @name) @class
(function_signature name: (_) @name) @function
(method_signature name: (_) @name) @method
(abstract_method_signature name: (_) @name) @method
(internal_module name: (_) @name) @module
(public_field_definition
  name: (property_identifier) @name
  value: [(arrow_function) (function_expression)]) @method
; `declare const x: T;`, a global declared for other files.
(program
  (ambient_declaration
    (lexical_declaration kind: "const"
      (variable_declarator name: (identifier) @name))) @constant)
(program
  (ambient_declaration
    (lexical_declaration kind: "let"
      (variable_declarator name: (identifier) @name))) @variable)
(program
  (ambient_declaration
    (variable_declaration
      (variable_declarator name: (identifier) @name))) @variable)
(program
  (export_statement
    (ambient_declaration
      (lexical_declaration kind: "const"
        (variable_declarator name: (identifier) @name))) @constant))
"#;

const GO_QUERY: &str = r#"
(function_declaration name: (_) @name) @function
(method_declaration name: (_) @name) @method
(type_spec name: (_) @name type: (struct_type)) @struct
(type_spec name: (_) @name type: (interface_type)) @interface
(type_spec name: (_) @name) @type
(type_alias name: (_) @name) @type
(source_file (const_declaration (const_spec name: (identifier) @name) @constant))
(source_file (var_declaration (var_spec name: (identifier) @name) @variable))
(source_file
  (var_declaration (var_spec_list (var_spec name: (identifier) @name) @variable)))
"#;

/// C functions and prototypes, shared with C++. The name sits inside the
/// declarator. A function returning a pointer has it under one pointer
/// declarator for each `*`, `char **names(void)`, which a query cannot follow
/// to any depth: `@declarator` hands those to [`declared_function`], which
/// finds the name or tells that a variable is declared, `char *p;`.
const C_FUNCTION_QUERY: &str = r#"
(function_definition
  declarator: (function_declarator declarator: (identifier) @name)) @function
(declaration
  declarator: (function_declarator declarator: (identifier) @name)) @function
(function_definition declarator: (pointer_declarator) @declarator) @function
(declaration declarator: (pointer_declarator) @declarator) @function
"#;

const C_TYPE_QUERY: &str = r#"
(struct_specifier name: (_) @name body: (_)) @struct
(union_specifier name: (_) @name body: (_)) @struct
(enum_specifier name: (_) @name body: (_)) @enum
(type_definition declarator: (type_identifier) @name) @type
(preproc_def name: (_) @name) @macro
(preproc_function_def name: (_) @name) @macro
"#;

/// C++ additions; `Foo::bar` defined outside its class is named `bar`.
const CPP_QUERY: &str = r#"
(function_definition
  declarator: (function_declarator
    declarator: [(field_identifier) (destructor_name) (operator_name)] @name)) @function
(function_definition
  declarator: (function_declarator
    declarator: (qualified_identifier name: (_) @name))) @function
(field_declaration
  declarator: (function_declarator declarator: (_) @name)) @function
; What returns a reference, and the members returning a pointer: see
; `declared_function`.
(function_definition declarator: (reference_declarator) @declarator) @function
(declaration declarator: (reference_declarator) @declarator) @function
(field_declaration
  declarator: [(pointer_declarator) (reference_declarator)] @declarator) @function
(class_specifier name: (_) @name body: (_)) @class
(namespace_definition name: (_) @name) @module
(alias_declaration name: (_) @name) @type
(concept_definition name: (_) @name) @type
"#;

const JAVA_QUERY: &str = r#"
(class_declaration name: (_) @name) @class
(record_declaration name: (_) @name) @class
(interface_declaration name: (_) @name) @interface
(annotation_type_declaration name: (_) @name) @interface
(enum_declaration name: (_) @name) @enum
(method_declaration name: (_) @name) @method
(constructor_declaration name: (_) @name) @method
"#;

const CSHARP_QUERY: &str = r#"
(class_declaration name: (_) @name) @class
(record_declaration name: (_) @name) @class
(struct_declaration name: (_) @name) @struct
(interface_declaration name: (_) @name) @interface
(enum_declaration name: (_) @name) @enum
(delegate_declaration name: (_) @name) @type
(namespace_declaration name: (_) @name) @module
(file_scoped_namespace_declaration name: (_) @name) @module
(method_declaration name: (_) @name) @method
(constructor_declaration name: (_) @name) @method
(local_function_statement name: (_) @name) @function
(property_declaration name: (_) @name) @variable
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Enum,
    Interface,
    Trait,
    Impl,
    Module,
    Constant,
    Type,
    Macro,
    Variable,
}

impl SymbolKind {
    /// Every kind, in the order the store writes them.
    pub const ALL: [Self; 13] = [
        Self::Function,
        Self::Method,
        Self::Class,
        Self::Struct,
        Self::Enum,
        Self::Interface,
        Self::Trait,
        Self::Impl,
        Self::Module,
        Self::Constant,
        Self::Type,
        Self::Macro,
        Self::Variable,
    ];

    /// Position in [`Self::ALL`], for compact storage. A match rather than a
    /// search, so a new kind cannot be left without a number.
    pub fn index(self) -> usize {
        match self {
            Self::Function => 0,
            Self::Method => 1,
            Self::Class => 2,
            Self::Struct => 3,
            Self::Enum => 4,
            Self::Interface => 5,
            Self::Trait => 6,
            Self::Impl => 7,
            Self::Module => 8,
            Self::Constant => 9,
            Self::Type => 10,
            Self::Macro => 11,
            Self::Variable => 12,
        }
    }

    /// The kind at `index` in [`Self::ALL`].
    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }
}

impl SymbolKind {
    fn from_capture(name: &str) -> Option<SymbolKind> {
        Some(match name {
            "function" => SymbolKind::Function,
            "method" => SymbolKind::Method,
            "class" => SymbolKind::Class,
            "struct" => SymbolKind::Struct,
            "enum" => SymbolKind::Enum,
            "interface" => SymbolKind::Interface,
            "trait" => SymbolKind::Trait,
            "impl" => SymbolKind::Impl,
            "module" => SymbolKind::Module,
            "namespace" => SymbolKind::Module,
            "constant" => SymbolKind::Constant,
            "type" => SymbolKind::Type,
            "macro" => SymbolKind::Macro,
            "variable" => SymbolKind::Variable,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SymbolKind::Function => "function",
            SymbolKind::Method => "method",
            SymbolKind::Class => "class",
            SymbolKind::Struct => "struct",
            SymbolKind::Enum => "enum",
            SymbolKind::Interface => "interface",
            SymbolKind::Trait => "trait",
            SymbolKind::Impl => "impl",
            SymbolKind::Module => "module",
            SymbolKind::Constant => "constant",
            SymbolKind::Type => "type",
            SymbolKind::Macro => "macro",
            SymbolKind::Variable => "variable",
        }
    }

    /// Kinds whose nested functions are reported as methods.
    fn is_container(self) -> bool {
        matches!(
            self,
            SymbolKind::Class | SymbolKind::Impl | SymbolKind::Trait | SymbolKind::Interface
        )
    }

    /// Kinds whose body is executable code that the pruner may elide.
    pub fn is_callable(self) -> bool {
        matches!(self, SymbolKind::Function | SymbolKind::Method)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    /// Qualified name of the enclosing symbol, e.g. `Foo` or `outer::Inner`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// One-line declaration header (everything before the body).
    pub signature: String,
    /// 1-based inclusive line range.
    pub start_line: usize,
    pub end_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    /// Byte range of the body block, if the definition has one.
    pub body: Option<(usize, usize)>,
    pub depth: usize,
}

impl Symbol {
    pub fn qualified_name(&self) -> String {
        match &self.parent {
            Some(p) => format!("{p}::{}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedFile {
    pub lang: Lang,
    pub symbols: Vec<Symbol>,
    /// True when tree-sitter had to recover from syntax errors.
    pub has_errors: bool,
    /// True when the symbol query ran out of time, so `symbols` holds only
    /// those found before that.
    pub incomplete: bool,
    /// Start bytes of every identifier token, ascending. Kept so reference
    /// search needs no re-parse; stored as deltas to keep the store compact.
    #[serde(with = "deltas")]
    pub idents: Vec<u32>,
}

/// Serde adapter writing an ascending `Vec<u32>` as successive differences.
mod deltas {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(values: &[u32], s: S) -> Result<S::Ok, S::Error> {
        let mut prev = 0;
        s.collect_seq(values.iter().map(|&v| {
            let d = v.saturating_sub(prev);
            prev = v;
            d
        }))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u32>, D::Error> {
        let mut acc = 0u32;
        Ok(Vec::<u32>::deserialize(d)?
            .into_iter()
            .map(|delta| {
                acc = acc.saturating_add(delta);
                acc
            })
            .collect())
    }
}

pub fn parse_path(path: &Path, source: &str) -> Result<ParsedFile, ParseError> {
    let lang = Lang::from_path(path)
        .ok_or_else(|| ParseError::UnsupportedLanguage(path.display().to_string()))?;
    let parsed = parse_source(lang, source)?;
    let is_header = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("h"));
    if !is_header || !parsed.has_errors {
        return Ok(parsed);
    }
    // `.h` does not tell C from C++. A file both grammars reject, for instance
    // over a macro, goes to the one that makes more of it. Re-parsing costs
    // twice the query budget, so a C header with a mistake of its own is only
    // tried again when something in it could be C++.
    if !parsed.symbols.is_empty() && !has_cpp_syntax(source) {
        return Ok(parsed);
    }
    let cpp = parse_source(Lang::Cpp, source)?;
    let better = !cpp.has_errors || cpp.symbols.len() > parsed.symbols.len();
    Ok(if better { cpp } else { parsed })
}

/// Tokens that parse as C++ but not as C, so a `.h` file holding one is worth
/// a second parse even when its C parse found symbols of its own.
fn has_cpp_syntax(source: &str) -> bool {
    const CPP_ONLY: [&str; 7] = [
        "//",
        "class ",
        "template",
        "namespace ",
        "public:",
        "private:",
        "using ",
    ];
    CPP_ONLY.iter().any(|token| source.contains(token))
}

/// Where the first syntax error in `source` is, as tree-sitter sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    /// 1-based line.
    pub line: usize,
    /// The token tree-sitter had to make up, for a missing one, such as `}`.
    pub missing: Option<String>,
}

/// The first ERROR or MISSING node of `source` parsed as `lang`, in source
/// order, or None when it parses cleanly.
pub fn first_syntax_error(lang: Lang, source: &str) -> Option<SyntaxError> {
    let mut parser = Parser::new();
    parser.set_language(&lang.grammar()).ok()?;
    let tree = parser.parse(source, None)?;
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if node.is_error() || node.is_missing() {
            return Some(SyntaxError {
                line: node.start_position().row + 1,
                missing: node.is_missing().then(|| node.kind().to_string()),
            });
        }
        // Only a subtree holding an error is worth entering.
        if node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

/// Time allowed for the symbol query on one file. Ordinary files need far less,
/// even a 2 MB data table about 6 s, but the query is quadratic on some broken
/// input: 2 MB of `[` would take most of an hour.
const QUERY_BUDGET: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(crate) struct DartDirectives {
    pub(crate) library: Option<String>,
    pub(crate) parts: Vec<String>,
    /// The boolean distinguishes a URI from a library name.
    pub(crate) part_of: Option<(String, bool)>,
}

/// Read only top-level AST directives; comments and string contents cannot
/// introduce a library relationship. Unsupported string escapes are skipped.
pub(crate) fn dart_directives(source: &str) -> DartDirectives {
    let mut result = DartDirectives::default();
    let mut parser = Parser::new();
    if parser.set_language(&Lang::Dart.grammar()).is_err() {
        return result;
    }
    let Some(tree) = parser.parse(source, None) else {
        return result;
    };
    let root = tree.root_node();
    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor).filter(|n| !n.has_error()) {
        let mut cursor = node.walk();
        match node.kind() {
            "library_name" => {
                result.library = node
                    .named_children(&mut cursor)
                    .find(|n| n.kind() == "dotted_identifier_list")
                    .and_then(|n| dart_library_name(n, source));
            }
            "part_directive" => {
                if let Some(uri) = node
                    .child_by_field_name("uri")
                    .and_then(|n| dart_uri(n, source))
                {
                    result.parts.push(uri);
                }
            }
            "part_of_directive" => {
                result.part_of = node
                    .named_children(&mut cursor)
                    .find_map(|n| match n.kind() {
                        "uri" => dart_uri(n, source).map(|value| (value, true)),
                        "dotted_identifier_list" => {
                            dart_library_name(n, source).map(|value| (value, false))
                        }
                        _ => None,
                    });
            }
            _ => {}
        }
    }
    result
}

fn dart_library_name(node: Node<'_>, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let pieces: Vec<_> = node
        .named_children(&mut cursor)
        .filter(|n| !n.is_extra())
        .map(|n| node_text(n, source))
        .collect();
    (!pieces.is_empty()).then(|| pieces.join("."))
}

fn dart_uri(node: Node<'_>, source: &str) -> Option<String> {
    let text = node_text(node, source);
    let (text, raw) = text
        .strip_prefix('r')
        .or_else(|| text.strip_prefix('R'))
        .map_or((text, false), |text| (text, true));
    let quote = text.chars().next()?;
    if !matches!(quote, '\'' | '"') || text.starts_with(&quote.to_string().repeat(3)) {
        return None;
    }
    let value = text.strip_prefix(quote)?.strip_suffix(quote)?;
    if value.contains(['\n', '\r', quote]) || (!raw && value.contains(['$', '\\'])) {
        return None;
    }
    Some(value.to_string())
}

pub fn parse_source(lang: Lang, source: &str) -> Result<ParsedFile, ParseError> {
    let mut parser = Parser::new();
    parser.set_language(&lang.grammar())?;
    let tree = parser.parse(source, None).ok_or(ParseError::NoTree)?;
    let root = tree.root_node();
    let (symbols, incomplete) = extract_symbols(lang, root, source, QUERY_BUDGET)?;
    Ok(ParsedFile {
        lang,
        symbols,
        has_errors: root.has_error(),
        incomplete,
        idents: collect_idents(lang, root, source),
    })
}

/// A bounded parse for navigation, returning the tree and symbol ranges from
/// the same source snapshot, without collecting the separate identifier index.
pub(crate) fn navigation_tree(
    lang: Lang,
    source: &str,
    budget: Duration,
) -> Result<(tree_sitter::Tree, Vec<Symbol>, bool), ParseError> {
    let started = Instant::now();
    let mut parser = Parser::new();
    parser.set_language(&lang.grammar())?;
    let mut progress = |_: &tree_sitter::ParseState| {
        if started.elapsed() < budget {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    };
    let bytes = source.as_bytes();
    let options = tree_sitter::ParseOptions::new().progress_callback(&mut progress);
    let tree = parser
        .parse_with_options(
            &mut |i, _| bytes.get(i..).unwrap_or_default(),
            None,
            Some(options),
        )
        .ok_or(ParseError::NoTree)?;
    let (symbols, incomplete) = extract_symbols(
        lang,
        tree.root_node(),
        source,
        budget.saturating_sub(started.elapsed()),
    )?;
    Ok((tree, symbols, incomplete))
}

/// Start bytes of identifier leaves (identifier, type_identifier,
/// field_identifier, property_identifier, ..., GDScript's `name` for the name
/// a definition declares, and Ruby's `constant` for a class, module or
/// constant name), in source order. Comments and string literals are not
/// identifiers, so they never appear here.
fn collect_idents(lang: Lang, root: Node<'_>, source: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cursor = root.walk();
    'walk: loop {
        let node = cursor.node();
        if node.child_count() == 0
            && (node.kind().ends_with("identifier")
                || node.kind() == "name"
                || (lang == Lang::Ruby && node.kind() == "constant"))
            && let Ok(start) = u32::try_from(
                node.start_byte()
                    + usize::from(
                        matches!(lang, Lang::Kotlin | Lang::Swift)
                            && node_text(node, source).starts_with('`'),
                    ),
            )
        {
            out.push(start);
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                break 'walk;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
    out
}

/// One identifier token in a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Occurrence {
    /// 1-based line.
    pub line: usize,
    /// 0-based byte column.
    pub column: usize,
    pub start_byte: usize,
}

/// Whether `c` can be part of an identifier token, for matching whole tokens.
pub fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Identifier tokens spelled exactly `name`, in source order, looked up in
/// the identifiers recorded at parse time (no re-parse).
pub fn identifier_occurrences(parsed: &ParsedFile, source: &str, name: &str) -> Vec<Occurrence> {
    if name.is_empty() || !source.contains(name) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let (mut line, mut line_start, mut counted) = (1, 0, 0);
    for &start in &parsed.idents {
        let start = start as usize;
        let Some(rest) = source.get(start..) else {
            continue;
        };
        let escaped = matches!(parsed.lang, Lang::Kotlin | Lang::Swift)
            && source.as_bytes().get(start.wrapping_sub(1)) == Some(&b'`');
        let whole_token = if escaped {
            rest.split_once('`').is_some_and(|(token, _)| token == name)
        } else {
            rest.strip_prefix(name)
                .is_some_and(|after| !after.starts_with(is_ident_char))
        };
        if !whole_token {
            continue;
        }
        // Idents are ascending, so line numbers are counted incrementally:
        // carry on from the end of the previous match, not its start.
        for (i, b) in source.as_bytes()[counted..start].iter().enumerate() {
            if *b == b'\n' {
                line += 1;
                line_start = counted + i + 1;
            }
        }
        counted = (start + name.len()).min(source.len());
        out.push(Occurrence {
            line,
            column: start - line_start,
            start_byte: start,
        });
    }
    out
}

/// Symbols under `root`, and whether `budget` ran out before the query ended.
fn extract_symbols(
    lang: Lang,
    root: Node<'_>,
    source: &str,
    budget: Duration,
) -> Result<(Vec<Symbol>, bool), ParseError> {
    let query = lang.query()?;
    let names = query.capture_names();
    let bytes = source.as_bytes();

    // (pattern_index, symbol) so overlapping patterns can be de-duplicated
    // in favour of the more specific (earlier) one.
    let mut found: Vec<(usize, Symbol)> = Vec::new();
    let started = Instant::now();
    let timed_out = Cell::new(false);
    let mut check_budget = |_: &_| {
        if started.elapsed() < budget {
            return ControlFlow::Continue(());
        }
        timed_out.set(true);
        ControlFlow::Break(())
    };
    let options = QueryCursorOptions::new().progress_callback(&mut check_budget);
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches_with_options(query, root, bytes, options);
    while let Some(m) = matches.next() {
        let mut def: Option<(Node<'_>, SymbolKind)> = None;
        let mut name_node: Option<Node<'_>> = None;
        for cap in m.captures() {
            let cap_name = names[cap.index as usize];
            if cap_name == "name" {
                name_node = Some(cap.node);
            } else if cap_name == "declarator" {
                name_node = declared_function(cap.node);
            } else if let Some(kind) = SymbolKind::from_capture(cap_name) {
                def = Some((cap.node, kind));
            }
        }
        let Some((node, mut kind)) = def else {
            continue;
        };
        let name_node = name_node.or_else(|| {
            (lang == Lang::Kotlin && node.kind() == "companion_object")
                .then(|| node.child_by_field_name("name").unwrap_or(node))
        });
        let Some(name_node) = name_node else {
            continue;
        };
        if lang == Lang::Kotlin && kind == SymbolKind::Class {
            let mut cursor = node.walk();
            if node.children(&mut cursor).any(|n| n.kind() == "interface") {
                kind = SymbolKind::Interface;
            }
        }
        if lang == Lang::Swift && kind == SymbolKind::Class {
            kind = match node
                .child_by_field_name("declaration_kind")
                .map(|n| node_text(n, source))
            {
                Some("struct") => SymbolKind::Struct,
                Some("enum") => SymbolKind::Enum,
                Some("extension") => SymbolKind::Impl,
                _ => SymbolKind::Class,
            };
        }
        if lang == Lang::Lua && !lua_symbol_supported(node, kind) {
            continue;
        }
        let (name_node, scope) = if lang == Lang::Lua {
            let leaf = name_node
                .child_by_field_name("method")
                .or_else(|| name_node.child_by_field_name("field"));
            (
                leaf.unwrap_or(name_node),
                leaf.and_then(|_| name_node.child_by_field_name("table"))
                    .map(|table| node_text(table, source).replace('.', "::")),
            )
        } else {
            (name_node, None)
        };
        if lang == Lang::Lua && kind == SymbolKind::Variable {
            let mut cursor = node.walk();
            if node
                .named_children(&mut cursor)
                .find(|n| n.kind() == "assignment_statement")
                .and_then(|n| n.named_child(0))
                .is_some_and(|variables| node_text(variables, source).contains("<const>"))
            {
                kind = SymbolKind::Constant;
            }
        }
        let name_node = if lang == Lang::Dart
            && name_node
                .parent()
                .is_some_and(|p| p.kind().contains("constructor_signature"))
        {
            let parent = name_node.parent().unwrap_or(name_node);
            let mut cursor = parent.walk();
            parent
                .children_by_field_name("name", &mut cursor)
                .filter(|n| n.is_named())
                .last()
                .unwrap_or(name_node)
        } else {
            name_node
        };
        let name = if lang == Lang::Kotlin && name_node.kind() == "companion_object" {
            "Companion".to_string()
        } else if matches!(lang, Lang::Kotlin | Lang::Swift) {
            let text = node_text(name_node, source);
            text.strip_prefix('`')
                .and_then(|s| s.strip_suffix('`'))
                .unwrap_or(text)
                .to_string()
        } else if lang == Lang::Php && kind == SymbolKind::Module {
            node_text(name_node, source).replace('\\', "::")
        } else if lang == Lang::Php && name_node.kind() == "variable_name" {
            node_text(name_node, source)
                .trim_start_matches('$')
                .to_string()
        } else {
            node_text(name_node, source).to_string()
        };
        // `void (*cb)(int);` in a class is a field holding a pointer, which
        // the member patterns take for a function named `(*cb)`.
        if name.is_empty()
            || is_require(name_node, source)
            || name_node.kind() == "parenthesized_declarator"
            || is_local_declaration(lang, node)
            || is_ruby_inner_constant(lang, node)
            || (lang == Lang::Php
                && name_node.kind() == "variable_name"
                && !matches!(node.kind(), "property_declaration" | "property_element"))
        {
            continue;
        }
        let node = if lang == Lang::Dart && kind == SymbolKind::Variable {
            dart_variable_node(node)
        } else if lang == Lang::Php
            && matches!(node.kind(), "property_declaration" | "const_declaration")
        {
            let element_kind = if node.kind() == "property_declaration" {
                "property_element"
            } else {
                "const_element"
            };
            let mut cursor = node.walk();
            if node
                .named_children(&mut cursor)
                .filter(|n| n.kind() == element_kind)
                .count()
                > 1
            {
                name_node.parent().unwrap_or(node)
            } else {
                node
            }
        } else if lang == Lang::Lua
            && node
                .parent()
                .is_some_and(|p| p.kind() == "variable_declaration")
        {
            node.parent().unwrap_or(node)
        } else {
            own_declarator(node, name_node)
        };
        // GDScript's body begins at the line break after the colon.
        let body_node = if lang == Lang::Dart && node.kind() == "member_declaration" {
            let mut cursor = node.walk();
            node.named_children(&mut cursor)
                .find(|n| n.kind() == "method_declaration")
                .and_then(find_body)
        } else {
            find_body(node)
        };
        let body = body_node.map(|b| {
            let text = node_text(b, source);
            let skipped = text.len() - text.trim_start().len();
            (b.start_byte() + skipped, b.end_byte())
        });
        let piece = swift_property_piece(lang, node, name_node);
        found.push((
            m.pattern_index,
            Symbol {
                name,
                kind,
                // Only the scope of `class A::B` for now; nesting below
                // puts the enclosing symbol in front of it.
                parent: scope
                    .or_else(|| ruby_scope(lang, name_node, source))
                    .or_else(|| {
                        (lang == Lang::Php && kind != SymbolKind::Module)
                            .then(|| php_scope(node, source))
                            .flatten()
                    }),
                signature: if let Some((start, end)) = piece {
                    source[start..end]
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                } else if lang == Lang::Lua && kind.is_callable() {
                    lua_callable(node)
                        .and_then(|n| n.child_by_field_name("parameters"))
                        .map(|params| {
                            source[node.start_byte()..params.end_byte()]
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_else(|| signature(node, body, source))
                } else {
                    signature(node, body, source)
                },
                start_line: piece.map_or(node.start_position().row + 1, |(start, _)| {
                    line_number(source, start)
                }),
                end_line: piece.map_or(node.end_position().row + 1, |(_, end)| {
                    line_number(source, end)
                }),
                start_byte: piece.map_or_else(|| declaration_start(node), |(start, _)| start),
                end_byte: piece.map_or_else(|| definition_end(node), |(_, end)| end),
                body,
                depth: 0,
            },
        ));
    }

    // Outer definitions first so the containment stack below works.
    found.sort_by(|(pa, a), (pb, b)| {
        a.start_byte
            .cmp(&b.start_byte)
            .then(b.end_byte.cmp(&a.end_byte))
            .then(pa.cmp(pb))
    });
    found.dedup_by(|(_, b), (_, a)| a.start_byte == b.start_byte && a.end_byte == b.end_byte);

    let mut symbols: Vec<Symbol> = Vec::with_capacity(found.len());
    let mut stack: Vec<usize> = Vec::new();
    for (_, mut sym) in found {
        while let Some(&top) = stack.last() {
            if symbols[top].end_byte >= sym.end_byte {
                break;
            }
            stack.pop();
        }
        let scope = sym.parent.take();
        if let Some(&top) = stack.last() {
            let parent = &symbols[top];
            if sym.kind == SymbolKind::Function && parent.kind.is_container() {
                sym.kind = SymbolKind::Method;
            }
            let outer = parent.qualified_name();
            sym.parent = Some(match scope {
                Some(scope) => format!("{outer}::{scope}"),
                None => outer,
            });
            sym.depth = parent.depth + 1;
        } else {
            sym.parent = scope;
        }
        stack.push(symbols.len());
        symbols.push(sym);
    }
    Ok((symbols, timed_out.get()))
}

/// Keep a complete Dart field declaration when it holds one name; retain
/// individual declarators for a comma-separated declaration.
fn dart_variable_node(node: Node<'_>) -> Node<'_> {
    let Some(list) = node.parent().filter(|p| {
        matches!(
            p.kind(),
            "initialized_identifier_list" | "static_final_declaration_list" | "identifier_list"
        )
    }) else {
        return node;
    };
    if list.named_child_count() != 1 {
        return node;
    }
    let declaration = list.parent().unwrap_or(node);
    declaration
        .parent()
        .filter(|p| p.kind() == "member_declaration")
        .unwrap_or(declaration)
}

/// A comma-separated Swift property owns its pattern, type and initializer,
/// but never the shared `var`/`let` prefix or another property's value.
fn swift_property_piece(lang: Lang, node: Node<'_>, name: Node<'_>) -> Option<(usize, usize)> {
    if lang != Lang::Swift || node.kind() != "property_declaration" {
        return None;
    }
    let mut cursor = node.walk();
    if node.children_by_field_name("name", &mut cursor).count() < 2 {
        return None;
    }
    let pattern = name.parent()?;
    let mut last = pattern;
    while let Some(next) = last.next_sibling() {
        if next.kind() == "," {
            break;
        }
        last = next;
    }
    Some((pattern.start_byte(), last.end_byte()))
}

fn php_scope(node: Node<'_>, source: &str) -> Option<String> {
    let mut ancestor = node.parent();
    while let Some(outer) = ancestor {
        if outer.kind() == "namespace_definition" {
            return None;
        }
        if matches!(
            outer.kind(),
            "class_declaration"
                | "interface_declaration"
                | "trait_declaration"
                | "function_definition"
                | "method_declaration"
        ) {
            return None;
        }
        if outer.kind() == "program" {
            let mut cursor = outer.walk();
            let namespace = outer
                .named_children(&mut cursor)
                .take_while(|n| n.start_byte() < node.start_byte())
                .filter(|n| n.kind() == "namespace_definition")
                .last()?;
            return namespace
                .child_by_field_name("name")
                .map(|n| node_text(n, source).replace('\\', "::"));
        }
        ancestor = outer.parent();
    }
    None
}

fn lua_callable(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "function_declaration" {
        return Some(node);
    }
    if let Some(value) = node.child_by_field_name("value") {
        return Some(value);
    }
    let assignment = if node.kind() == "variable_declaration" {
        node.named_child(0)?
    } else {
        node
    };
    let mut cursor = assignment.walk();
    assignment
        .named_children(&mut cursor)
        .find(|n| n.kind() == "expression_list")?
        .named_child(0)
}

/// Only single-name assignments have an unambiguous edit range in this model.
fn lua_symbol_supported(node: Node<'_>, kind: SymbolKind) -> bool {
    if node.kind() == "field" && node.child(0).is_some_and(|n| n.kind() == "[") {
        return false;
    }
    if kind != SymbolKind::Variable {
        return true;
    }
    let Some(assignment) = node.named_child(0) else {
        return false;
    };
    let Some(variables) = assignment.named_child(0) else {
        return false;
    };
    let mut cursor = variables.walk();
    if variables
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "identifier")
        .count()
        != 1
    {
        return false;
    }
    let mut parent = node.parent();
    while let Some(outer) = parent {
        if outer.kind() == "block" {
            return false;
        }
        parent = outer.parent();
    }
    true
}

/// Use grammar comment ranges, so long strings and mismatched `]=]` delimiters
/// cannot be mistaken for documentation attached to the next definition.
fn lua_attached_start(source: &str, mut start: usize) -> usize {
    let mut parser = Parser::new();
    if parser.set_language(&Lang::Lua.grammar()).is_err() {
        return start;
    }
    let Some(tree) = parser.parse(source, None) else {
        return start;
    };
    let mut comments = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if node.kind() == "comment" {
            comments.push((node.start_byte(), node.end_byte()));
        }
        if cursor.goto_first_child() || cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                for (open, close) in comments.into_iter().rev() {
                    if close <= start
                        && source[close..start].trim().is_empty()
                        && source[close..start].bytes().filter(|&b| b == b'\n').count() <= 1
                    {
                        let line = line_start(source, open);
                        if source[line..open].trim().is_empty() {
                            start = line;
                        }
                    }
                }
                return start;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// The scope written before the name of a Ruby `class Admin::User`, here
/// `Admin`: the class is defined inside it.
fn ruby_scope(lang: Lang, name: Node<'_>, source: &str) -> Option<String> {
    if lang != Lang::Ruby {
        return None;
    }
    let scope = name.parent().filter(|p| p.kind() == "scope_resolution")?;
    let text = node_text(scope.child_by_field_name("scope")?, source);
    let text: String = text.split_whitespace().collect();
    let text = text.trim_start_matches("::");
    (!text.is_empty()).then(|| text.to_string())
}

/// Whether `node` is a Ruby constant assigned as the value of another
/// assignment (`B` in `A = B = 1`) or inside a block, which is no definition
/// of the enclosing scope.
fn is_ruby_inner_constant(lang: Lang, node: Node<'_>) -> bool {
    if lang != Lang::Ruby || node.kind() != "assignment" {
        return false;
    }
    let mut parent = node.parent();
    if parent.is_some_and(|p| p.kind() == "assignment") {
        return true;
    }
    while let Some(outer) = parent {
        match outer.kind() {
            "block" | "do_block" => return true,
            "class" | "module" | "singleton_class" | "method" | "singleton_method" | "program" => {
                return false;
            }
            _ => {}
        }
        parent = outer.parent();
    }
    false
}

/// Where the definition `node` ends. A class field holding a function ends
/// with the `;` after it when it has one, which the grammar keeps outside the
/// field: replacing or deleting the field would otherwise leave that `;`.
fn definition_end(node: Node<'_>) -> usize {
    let is_field = matches!(node.kind(), "field_definition" | "public_field_definition");
    match node.next_sibling() {
        Some(next) if is_field && next.kind() == ";" => next.end_byte(),
        _ => node.end_byte(),
    }
}

/// The name of the function that a C or C++ `declarator` declares under the
/// `*` and `&` of what it returns, however many: `f` in `char **f(void)` and
/// `Buf::f` in `char *&Buf::f()`. None when it declares anything else, such as
/// a variable, `char *p;`, or a pointer to a function, `char *(*f)(int);`.
fn declared_function(mut declarator: Node<'_>) -> Option<Node<'_>> {
    loop {
        declarator = match declarator.kind() {
            "pointer_declarator" => declarator.child_by_field_name("declarator")?,
            // The declarator follows the `&`, in no field.
            "reference_declarator" => {
                let last = u32::try_from(declarator.named_child_count()).ok()?;
                declarator.named_child(last.checked_sub(1)?)?
            }
            "function_declarator" => break,
            _ => return None,
        };
    }
    let mut name = declarator.child_by_field_name("declarator")?;
    while name.kind() == "qualified_identifier" {
        name = name.child_by_field_name("name")?;
    }
    (name.kind() != "parenthesized_declarator").then_some(name)
}

/// Whether `node` is a C or C++ declaration inside a function body. One
/// shaped like a prototype there is nearly always a variable built from
/// arguments, `Buf b(s);`, which the grammar cannot tell from a function.
fn is_local_declaration(lang: Lang, node: Node<'_>) -> bool {
    if !matches!(lang, Lang::C | Lang::Cpp) || node.kind() != "declaration" {
        return false;
    }
    let mut parent = node.parent();
    while let Some(outer) = parent {
        match outer.kind() {
            "compound_statement" => return true,
            // A member of a class defined in a function body is no local.
            "field_declaration_list" => return false,
            _ => {}
        }
        parent = outer.parent();
    }
    false
}

/// `const fs = require("fs")` is an import, not a definition of the file.
fn is_require(name: Node<'_>, source: &str) -> bool {
    name.parent()
        .filter(|d| d.kind() == "variable_declarator")
        .and_then(|d| d.child_by_field_name("value"))
        .filter(|v| v.kind() == "call_expression")
        .and_then(|call| call.child_by_field_name("function"))
        .is_some_and(|f| node_text(f, source) == "require")
}

fn node_text<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    source.get(node.byte_range()).unwrap_or("")
}

/// In `const a = () => 1, b = () => 2` the declaration holds several functions,
/// so each one is only its declarator: as the whole declaration they would be
/// one symbol, and replacing it would delete the others.
fn own_declarator<'t>(node: Node<'t>, name: Node<'t>) -> Node<'t> {
    let mut cursor = node.walk();
    let declarators = node
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "variable_declarator")
        .count();
    match name.parent() {
        Some(declarator) if declarators > 1 => declarator,
        _ => node,
    }
}

/// Locate the block that holds a definition's implementation.
fn find_body(node: Node<'_>) -> Option<Node<'_>> {
    if matches!(
        node.kind(),
        "assignment_statement" | "variable_declaration" | "field"
    ) {
        let value = node.child_by_field_name("value").or_else(|| {
            let assignment = if node.kind() == "variable_declaration" {
                node.named_child(0)?
            } else {
                node
            };
            let mut cursor = assignment.walk();
            assignment
                .named_children(&mut cursor)
                .find(|n| n.kind() == "expression_list")?
                .named_child(0)
        });
        if let Some(value) = value.filter(|v| v.kind() == "function_definition") {
            return value.child_by_field_name("body");
        }
    }
    if node.kind() == "subscript_declaration" {
        let mut cursor = node.walk();
        return node
            .named_children(&mut cursor)
            .find(|n| n.kind() == "computed_property");
    }
    if let Some(body) = node.child_by_field_name("computed_value") {
        return Some(body);
    }
    if let Some(body) = node.child_by_field_name("body") {
        return Some(body);
    }
    if matches!(
        node.kind(),
        "function_declaration" | "class_declaration" | "object_declaration" | "companion_object"
    ) {
        let mut cursor = node.walk();
        if let Some(body) = node
            .named_children(&mut cursor)
            .find(|n| matches!(n.kind(), "function_body" | "class_body" | "enum_class_body"))
        {
            return Some(body);
        }
    }
    match node.kind() {
        // `f = () => {...}`, as a variable or a class field.
        "variable_declarator" | "field_definition" | "public_field_definition" => {
            return node
                .child_by_field_name("value")?
                .child_by_field_name("body");
        }
        // `exports.f = function () {...};`
        "expression_statement" => {
            return node
                .named_child(0)?
                .child_by_field_name("right")?
                .child_by_field_name("body");
        }
        _ => {}
    }
    // `const f = () => {...}` keeps the body on the declarator's value.
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|c| c.kind() == "variable_declarator")
        .find_map(|d| d.child_by_field_name("value"))
        .and_then(|v| v.child_by_field_name("body"))
}

const MAX_SIGNATURE_LEN: usize = 240;

/// Where the header ends: at the body, or before comments right above it.
fn header_end(node: Node<'_>, body_start: usize) -> usize {
    let mut cursor = node.walk();
    let mut end = body_start;
    let before_body: Vec<Node<'_>> = node
        .children(&mut cursor)
        .take_while(|child| child.end_byte() <= body_start)
        .collect();
    for child in before_body.iter().rev() {
        if !child.is_extra() {
            break;
        }
        end = child.start_byte();
    }
    end
}

/// The declaration header: text up to the body, whitespace-collapsed.
fn signature(node: Node<'_>, body: Option<(usize, usize)>, source: &str) -> String {
    let start = node.start_byte();
    let end = match body {
        Some((body_start, _)) => header_end(node, body_start),
        None => node.end_byte(),
    };
    let raw = source.get(start..end).unwrap_or("");
    // Without a body, keep only the first line (e.g. `type Foo = ...`).
    let raw = if body.is_none() {
        raw.lines().next().unwrap_or("")
    } else {
        raw
    };
    let mut sig = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed_len = sig
        .trim_end_matches(|c: char| c == '{' || c == ':' || c == '=' || c.is_whitespace())
        .len();
    sig.truncate(trimmed_len);
    if sig.len() > MAX_SIGNATURE_LEN {
        let mut cut = MAX_SIGNATURE_LEN;
        while !sig.is_char_boundary(cut) {
            cut -= 1;
        }
        sig.truncate(cut);
        sig.push('…');
    }
    sig
}

/// Byte offset of the start of the line holding `byte`.
fn line_start(source: &str, byte: usize) -> usize {
    source[..byte].rfind('\n').map_or(0, |i| i + 1)
}

/// 1-based line number of `byte`.
pub fn line_number(source: &str, byte: usize) -> usize {
    let mut cut = byte.min(source.len());
    while !source.is_char_boundary(cut) {
        cut -= 1;
    }
    source[..cut].matches('\n').count() + 1
}

/// Where the lines of `sym` begin: the start of its first line, moved up
/// over the doc comments, attributes and decorators directly above it, but
/// never into the lines of a symbol that ends before it, nor above the first
/// line of the body of a symbol around it. When other code precedes `sym` on
/// its first line, that code is not part of the symbol, so it begins exactly
/// at its own first byte.
pub fn symbol_start(parsed: &ParsedFile, source: &str, sym: &Symbol) -> usize {
    let line = line_start(source, sym.start_byte);
    if !source[line..sym.start_byte].trim().is_empty() {
        return sym.start_byte;
    }
    let floor = parsed
        .symbols
        .iter()
        .filter_map(|s| {
            if s.end_byte <= sym.start_byte {
                Some(next_line(source, s.end_byte))
            } else if s.start_byte <= sym.start_byte
                && s.end_byte >= sym.end_byte
                && (s.start_byte, s.end_byte) != (sym.start_byte, sym.end_byte)
            {
                let floor = body_floor(source, s);
                Some(if parsed.lang == Lang::Lua {
                    lua_attached_start(source, floor)
                        .max(next_line(source, s.start_byte).min(floor))
                } else {
                    floor
                })
            } else {
                None
            }
        })
        .max()
        .unwrap_or(0)
        .min(line);
    attached_start(parsed.lang, source, line).max(floor)
}

/// Byte offset of the start of the line after the one holding `byte`.
fn next_line(source: &str, byte: usize) -> usize {
    source[byte..]
        .find('\n')
        .map_or(source.len(), |i| byte + i + 1)
}

/// The first line a member of `outer` can begin on: the line its body starts
/// on when that line holds nothing else before it (an indented block), else
/// the line after the one that opens the body or, without a body, the
/// definition. An indented block starts at its first statement, so the
/// comment lines right above that one count as inside it too.
fn body_floor(source: &str, outer: &Symbol) -> usize {
    match outer.body {
        Some((body, _)) => {
            let mut line = line_start(source, body);
            let own_line = source[line..body].trim().is_empty();
            if !own_line || source[body..].starts_with('{') {
                return next_line(source, body);
            }
            while line > 0 {
                let prev = line_start(source, line - 1);
                if !source[prev..line].trim().starts_with('#') {
                    break;
                }
                line = prev;
            }
            line
        }
        None => next_line(source, outer.start_byte),
    }
}

/// The first byte of the declaration around `node`, taking in what the grammar
/// keeps outside the definition but that belongs to it when it shares its
/// first line: `export` and `declare`, Go's `type`, `template <...>`,
/// `extern "C"`, and attributes or decorators written in front of it.
fn declaration_start(node: Node<'_>) -> usize {
    let row = node.start_position().row;
    let mut current = node;
    loop {
        if let Some(prev) = current.prev_named_sibling()
            && matches!(prev.kind(), "attribute_item" | "decorator")
            && prev.start_position().row == row
        {
            current = prev;
            continue;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        let wraps = match parent.kind() {
            "export_statement"
            | "ambient_declaration"
            | "template_declaration"
            | "linkage_specification" => true,
            // `type T int` holds one spec; `type ( ... )` is a group of them.
            "type_declaration" | "const_declaration" | "var_declaration" => {
                parent.child_count() == 2
            }
            _ => false,
        };
        if !wraps || parent.start_position().row != row {
            break;
        }
        current = parent;
    }
    current.start_byte()
}

/// Move `start` (a line start) up over the comment, attribute and decorator
/// lines directly above it, so code inserted there does not split them from
/// the definition they belong to. Attributes and decorators spanning several
/// lines (`#[tool(\n  ...\n)]`, `@route(\n  ...\n)`) count as a whole, and so
/// does a block comment. A line of code is never taken, whatever it starts or
/// ends with: `*x = 1;`, `[a, b] = [b, a];`, or a call ending in `)` below a
/// decorated definition.
fn attached_start(lang: Lang, source: &str, mut start: usize) -> usize {
    if lang == Lang::Lua {
        return lua_attached_start(source, start);
    }
    /// How far up a multi-line attribute's opening line is looked for.
    const MAX_ATTRIBUTE_LINES: usize = 30;
    let hash_comments = matches!(lang, Lang::Python | Lang::GdScript | Lang::Ruby);
    // `[Test]` in C#, `[[nodiscard]]` in C and C++; elsewhere a line starting
    // with `[` is code.
    let bracket_attributes = matches!(lang, Lang::C | Lang::Cpp | Lang::CSharp);
    // Ruby has neither; its `@name` is an instance variable.
    let opens_attribute = |text: &str| {
        (lang != Lang::Ruby && text.starts_with('@'))
            || (!hash_comments && text.starts_with("#["))
            || (bracket_attributes && text.starts_with('['))
    };
    while start > 0 {
        let prev = line_start(source, start - 1);
        let text = source[prev..start].trim();
        if text.is_empty() {
            break;
        }
        let comment = if hash_comments {
            text.starts_with('#')
        } else {
            text.starts_with("//")
        };
        // A Ruby `=begin ... =end` block comment, and a one-line Sorbet
        // `sig { ... }` signature.
        if lang == Lang::Ruby {
            if text.starts_with("=end") {
                match ruby_block_comment_start(source, prev) {
                    Some(open) => {
                        start = open;
                        continue;
                    }
                    None => break,
                }
            }
            let sig =
                text.starts_with("sig {") || text.starts_with("sig{") || text.starts_with("sig(");
            if sig && text.ends_with('}') && brackets(lang, text).1 {
                start = prev;
                continue;
            }
        }
        // A whole attribute or decorator on one line.
        let attribute = opens_attribute(text)
            && brackets(lang, text).1
            && (!text.starts_with('[') || text.ends_with(']'));
        if comment || attribute {
            start = prev;
            continue;
        }
        if !hash_comments && text.ends_with("*/") {
            match block_comment_start(source, prev, start) {
                Some(open) => {
                    start = open;
                    continue;
                }
                None => break,
            }
        }
        // The closing line of a multi-line attribute: find where it opens,
        // without crossing a blank line. The lines from there must be that
        // one attribute, closing only here.
        if !(text.ends_with(']') || text.ends_with(')')) {
            break;
        }
        let mut line = prev;
        let mut opening = None;
        for _ in 0..MAX_ATTRIBUTE_LINES {
            if line == 0 {
                break;
            }
            line = line_start(source, line - 1);
            let text = source[line..].lines().next().unwrap_or("").trim();
            if text.is_empty() {
                break;
            }
            let span = &source[line..start];
            // It opens here only when this line leaves a bracket open.
            if opens_attribute(text)
                && !brackets(lang, text).1
                && brackets(lang, span)
                    .0
                    .is_some_and(|end| span[end..].trim().is_empty())
            {
                opening = Some(line);
                break;
            }
        }
        match opening {
            Some(line) => start = line,
            None => break,
        }
    }
    start
}

/// The start of the `=begin` line of the Ruby block comment that the line
/// `close` ends with `=end`.
fn ruby_block_comment_start(source: &str, close: usize) -> Option<usize> {
    let head = &source[..close];
    match head.rfind("\n=begin") {
        Some(i) => Some(i + 1),
        None => head.starts_with("=begin").then_some(0),
    }
}

/// Where a Ruby percent literal such as `%w[a (]` at the start of `text`
/// ends, as the offset past its closing delimiter, or the length of `text`
/// when it is not closed. None when `text` does not start one: `%` alone is
/// the modulo operator.
fn ruby_percent_literal_end(text: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    chars.next().filter(|&(_, c)| c == '%')?;
    chars.next().filter(|&(_, c)| "wWiIqQrsx".contains(c))?;
    let (open_at, open) = chars.next().filter(|&(_, c)| c.is_ascii_punctuation())?;
    let close = match open {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '<' => '>',
        other => other,
    };
    let mut depth = 1usize;
    let mut escaped = false;
    for (i, c) in text[open_at + 1..].char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(open_at + 1 + i + 1);
            }
        } else if c == open && open != close {
            depth += 1;
        }
    }
    Some(text.len())
}

/// Where the first bracket group of `text` closes, as the offset past its
/// closing bracket, and whether every bracket of `text` is closed in order.
/// Brackets inside quotes do not count.
fn brackets(lang: Lang, text: &str) -> (Option<usize>, bool) {
    let single_quotes = matches!(
        lang,
        Lang::Python
            | Lang::GdScript
            | Lang::Ruby
            | Lang::JavaScript
            | Lang::TypeScript
            | Lang::Tsx
    );
    let mut depth = 0usize;
    let mut first = None;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut skip_to = 0;
    for (i, c) in text.char_indices() {
        if i < skip_to {
            continue;
        }
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' => quote = Some(c),
            '\'' if single_quotes => quote = Some(c),
            // The rest of the line is a comment.
            '#' if matches!(lang, Lang::Python | Lang::GdScript | Lang::Ruby) => break,
            '/' if !matches!(lang, Lang::Python | Lang::GdScript | Lang::Ruby)
                && text[i..].starts_with("//") =>
            {
                break;
            }
            '%' if lang == Lang::Ruby => {
                if let Some(end) = ruby_percent_literal_end(&text[i..]) {
                    skip_to = i + end;
                }
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                let Some(left) = depth.checked_sub(1) else {
                    return (first, false);
                };
                depth = left;
                if depth == 0 && first.is_none() {
                    first = Some(i + 1);
                }
            }
            _ => {}
        }
    }
    (first, depth == 0 && quote.is_none())
}

/// The start of the line opening the block comment that the line
/// `close..end` closes with `*/`, when that comment has its lines to itself:
/// None when code shares its first or last line, such as `f(); /* note */`.
fn block_comment_start(source: &str, close: usize, end: usize) -> Option<usize> {
    /// How far up the comment's opening line is looked for.
    const MAX_COMMENT_LINES: usize = 500;
    let text = source[close..end].trim();
    let inner = text.strip_suffix("*/")?;
    if text.starts_with("/*") {
        // `/* a */ f(); /* b */` is code between two comments.
        return (!inner.contains("*/")).then_some(close);
    }
    if inner.contains("/*") {
        return None;
    }
    let mut line = close;
    for _ in 0..MAX_COMMENT_LINES {
        if line == 0 {
            break;
        }
        line = line_start(source, line - 1);
        let text = source[line..].lines().next().unwrap_or("").trim();
        if text.contains("*/") {
            break;
        }
        if text.starts_with("/*") {
            return Some(line);
        }
        if text.contains("/*") {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functions_sharing_a_declaration_are_separate_symbols() {
        let source = "const a = () => { 1 }, n = 1, b = function () {};\nconst c = () => 3;\n";
        for lang in [Lang::JavaScript, Lang::TypeScript] {
            let parsed = parse_source(lang, source).unwrap();
            let found: Vec<_> = parsed
                .symbols
                .iter()
                .map(|s| (s.name.as_str(), &source[s.start_byte..s.end_byte]))
                .collect();
            assert_eq!(
                found,
                [
                    ("a", "a = () => { 1 }"),
                    ("n", "n = 1"),
                    ("b", "b = function () {}"),
                    ("c", "const c = () => 3;"),
                ]
            );
            let body = parsed.symbols[0].body.unwrap();
            assert_eq!(&source[body.0..body.1], "{ 1 }");
        }
    }

    fn names(parsed: &ParsedFile) -> Vec<(String, SymbolKind)> {
        parsed
            .symbols
            .iter()
            .map(|s| (s.qualified_name(), s.kind))
            .collect()
    }

    #[test]
    fn all_queries_compile() {
        for lang in Lang::ALL {
            lang.query()
                .unwrap_or_else(|e| panic!("{}: {e}", lang.name()));
        }
    }

    #[test]
    fn index_is_the_position_in_all() {
        for (i, lang) in Lang::ALL.into_iter().enumerate() {
            assert_eq!(lang.index(), i, "{lang:?}");
            assert_eq!(Lang::from_index(i), Some(lang));
        }
        for (i, kind) in SymbolKind::ALL.into_iter().enumerate() {
            assert_eq!(kind.index(), i, "{kind:?}");
            assert_eq!(SymbolKind::from_index(i), Some(kind));
        }
    }

    #[test]
    fn detects_language_from_extension() {
        assert_eq!(Lang::from_path(Path::new("a/b.rs")), Some(Lang::Rust));
        assert_eq!(Lang::from_path(Path::new("app/cart.rb")), Some(Lang::Ruby));
        assert_eq!(Lang::from_path(Path::new("Rakefile")), None);
        assert_eq!(Lang::from_path(Path::new("x.gemspec")), Some(Lang::Ruby));
        assert_eq!(Lang::from_path(Path::new("config.ru")), Some(Lang::Ruby));
        assert_eq!(Lang::from_path(Path::new("a.jbuilder")), Some(Lang::Ruby));
        assert_eq!(Lang::from_path(Path::new("x.TSX")), Some(Lang::Tsx));
        assert_eq!(Lang::from_path(Path::new("x.mjs")), Some(Lang::JavaScript));
        assert_eq!(Lang::from_path(Path::new("x.h")), Some(Lang::C));
        assert_eq!(Lang::from_path(Path::new("x.hpp")), Some(Lang::Cpp));
        assert_eq!(Lang::from_path(Path::new("x.inl")), Some(Lang::Cpp));
        assert_eq!(Lang::from_path(Path::new("x.tcc")), Some(Lang::Cpp));
        assert_eq!(Lang::from_path(Path::new("X.java")), Some(Lang::Java));
        assert_eq!(Lang::from_path(Path::new("X.cs")), Some(Lang::CSharp));
        assert_eq!(
            Lang::from_path(Path::new("player.gd")),
            Some(Lang::GdScript)
        );
        assert_eq!(Lang::from_path(Path::new("Makefile")), None);
    }

    #[test]
    fn rust_symbols() {
        let src = r#"
struct Point { x: i32 }
enum Color { Red }
trait Shape { fn area(&self) -> f64; }
impl Point {
    pub fn new(x: i32) -> Self {
        Point { x }
    }
}
mod util {
    pub fn helper() {}
}
const MAX: usize = 3;
macro_rules! m { () => {} }
"#;
        let parsed = parse_source(Lang::Rust, src).unwrap();
        assert!(!parsed.has_errors);
        assert_eq!(
            names(&parsed),
            vec![
                ("Point".into(), SymbolKind::Struct),
                ("Color".into(), SymbolKind::Enum),
                ("Shape".into(), SymbolKind::Trait),
                ("Shape::area".into(), SymbolKind::Method),
                ("Point".into(), SymbolKind::Impl),
                ("Point::new".into(), SymbolKind::Method),
                ("util".into(), SymbolKind::Module),
                ("util::helper".into(), SymbolKind::Function),
                ("MAX".into(), SymbolKind::Constant),
                ("m".into(), SymbolKind::Macro),
            ]
        );
        let new = &parsed.symbols[5];
        assert_eq!(new.signature, "pub fn new(x: i32) -> Self");
        assert_eq!((new.start_line, new.end_line), (6, 8));
        assert!(new.body.is_some());
    }

    #[test]
    fn python_symbols() {
        let src = "class A:\n    def m(self, x):\n        return x\n\ndef f():\n    pass\n";
        let parsed = parse_source(Lang::Python, src).unwrap();
        assert_eq!(
            names(&parsed),
            vec![
                ("A".into(), SymbolKind::Class),
                ("A::m".into(), SymbolKind::Method),
                ("f".into(), SymbolKind::Function),
            ]
        );
        assert_eq!(parsed.symbols[1].signature, "def m(self, x)");
    }

    #[test]
    fn javascript_symbols() {
        let src = "function a() {}\nconst b = (x) => { return x; };\nclass C { run() {} }\n";
        let parsed = parse_source(Lang::JavaScript, src).unwrap();
        assert_eq!(
            names(&parsed),
            vec![
                ("a".into(), SymbolKind::Function),
                ("b".into(), SymbolKind::Function),
                ("C".into(), SymbolKind::Class),
                ("C::run".into(), SymbolKind::Method),
            ]
        );
        assert!(parsed.symbols[1].body.is_some());
    }

    #[test]
    fn typescript_symbols() {
        let src = "interface I { go(): void }\ntype T = number;\nexport class K { m(): void {} }\nenum E { A }\n";
        let parsed = parse_source(Lang::TypeScript, src).unwrap();
        assert_eq!(
            names(&parsed),
            vec![
                ("I".into(), SymbolKind::Interface),
                ("I::go".into(), SymbolKind::Method),
                ("T".into(), SymbolKind::Type),
                ("K".into(), SymbolKind::Class),
                ("K::m".into(), SymbolKind::Method),
                ("E".into(), SymbolKind::Enum),
            ]
        );
    }

    #[test]
    fn typescript_declared_globals() {
        let src = "declare const A: string;\ndeclare let b: number;\ndeclare var c: number;\n\
                   export declare const D: string;\nfunction f() { const local = 1; }\n";
        let parsed = parse_source(Lang::TypeScript, src).unwrap();
        assert_eq!(
            names(&parsed),
            vec![
                ("A".into(), SymbolKind::Constant),
                ("b".into(), SymbolKind::Variable),
                ("c".into(), SymbolKind::Variable),
                ("D".into(), SymbolKind::Constant),
                ("f".into(), SymbolKind::Function),
            ]
        );
    }

    #[test]
    fn go_symbols() {
        let src = "package p\ntype S struct { A int }\ntype R interface { Do() }\ntype N int\nfunc F() {}\nfunc (s *S) M() {}\n";
        let parsed = parse_source(Lang::Go, src).unwrap();
        assert_eq!(
            names(&parsed),
            vec![
                ("S".into(), SymbolKind::Struct),
                ("R".into(), SymbolKind::Interface),
                ("N".into(), SymbolKind::Type),
                ("F".into(), SymbolKind::Function),
                ("M".into(), SymbolKind::Method),
            ]
        );
    }

    #[test]
    fn c_symbols() {
        let src = "#define MAX 10\n#define SQ(x) ((x) * (x))\nstruct point { int x; };\nenum color { RED };\ntypedef unsigned long ulong;\nint add(int a, int b);\nint add(int a, int b) { return a + b; }\nchar *name(void) { return 0; }\n";
        let parsed = parse_source(Lang::C, src).unwrap();
        assert_eq!(
            names(&parsed),
            vec![
                ("MAX".into(), SymbolKind::Macro),
                ("SQ".into(), SymbolKind::Macro),
                ("point".into(), SymbolKind::Struct),
                ("color".into(), SymbolKind::Enum),
                ("ulong".into(), SymbolKind::Type),
                ("add".into(), SymbolKind::Function),
                ("add".into(), SymbolKind::Function),
                ("name".into(), SymbolKind::Function),
            ]
        );
        let add = &parsed.symbols[6];
        assert_eq!(add.signature, "int add(int a, int b)");
        assert!(add.body.is_some());
    }

    #[test]
    fn cpp_symbols() {
        let src = "namespace ns {\nclass Widget {\n public:\n  Widget();\n  ~Widget() {}\n  int size() const { return 0; }\n};\nWidget::Widget() {}\nint &Widget::ref() { return n; }\nusing Id = int;\n}\n";
        let parsed = parse_source(Lang::Cpp, src).unwrap();
        let got: Vec<_> = parsed
            .symbols
            .iter()
            .map(|s| (s.qualified_name(), s.kind))
            .collect();
        assert_eq!(
            got,
            vec![
                ("ns".into(), SymbolKind::Module),
                ("ns::Widget".into(), SymbolKind::Class),
                ("ns::Widget::Widget".into(), SymbolKind::Method),
                ("ns::Widget::~Widget".into(), SymbolKind::Method),
                ("ns::Widget::size".into(), SymbolKind::Method),
                ("ns::Widget".into(), SymbolKind::Function),
                ("ns::ref".into(), SymbolKind::Function),
                ("ns::Id".into(), SymbolKind::Type),
            ]
        );
    }

    #[test]
    fn java_symbols() {
        let src = "package p;\npublic class Shop {\n  public Shop() {}\n  void buy(int n) {}\n  interface Item { int price(); }\n  enum Size { S, M }\n  record Pair(int a, int b) {}\n}\n";
        let parsed = parse_source(Lang::Java, src).unwrap();
        let got: Vec<_> = parsed
            .symbols
            .iter()
            .map(|s| (s.qualified_name(), s.kind))
            .collect();
        assert_eq!(
            got,
            vec![
                ("Shop".into(), SymbolKind::Class),
                ("Shop::Shop".into(), SymbolKind::Method),
                ("Shop::buy".into(), SymbolKind::Method),
                ("Shop::Item".into(), SymbolKind::Interface),
                ("Shop::Item::price".into(), SymbolKind::Method),
                ("Shop::Size".into(), SymbolKind::Enum),
                ("Shop::Pair".into(), SymbolKind::Class),
            ]
        );
    }

    #[test]
    fn csharp_symbols() {
        let src = "namespace App {\n  public struct Point { }\n  interface IShape { double Area(); }\n  public class Circle : IShape {\n    public Circle() { }\n    public double Area() { return 0; }\n  }\n  enum Kind { A }\n  delegate void Handler();\n}\n";
        let parsed = parse_source(Lang::CSharp, src).unwrap();
        let got: Vec<_> = parsed
            .symbols
            .iter()
            .map(|s| (s.qualified_name(), s.kind))
            .collect();
        assert_eq!(
            got,
            vec![
                ("App".into(), SymbolKind::Module),
                ("App::Point".into(), SymbolKind::Struct),
                ("App::IShape".into(), SymbolKind::Interface),
                ("App::IShape::Area".into(), SymbolKind::Method),
                ("App::Circle".into(), SymbolKind::Class),
                ("App::Circle::Circle".into(), SymbolKind::Method),
                ("App::Circle::Area".into(), SymbolKind::Method),
                ("App::Kind".into(), SymbolKind::Enum),
                ("App::Handler".into(), SymbolKind::Type),
            ]
        );
    }

    #[test]
    fn first_syntax_error_finds_the_earliest() {
        assert_eq!(first_syntax_error(Lang::Rust, "fn a() {}\n"), None);
        let err = first_syntax_error(Lang::Rust, "fn a() {}\nfn b() { let = 1; }\nfn c( {}\n");
        assert_eq!(err.map(|e| e.line), Some(2));
        let err = first_syntax_error(Lang::Rust, "fn a() {}\nfn c(x: u8 {}\n");
        assert_eq!(
            err,
            Some(SyntaxError {
                line: 2,
                missing: Some(")".into()),
            })
        );
        let err = first_syntax_error(Lang::Go, "package p\n\nfunc f() {\n\tx := (1\n}\n");
        assert_eq!(err.map(|e| e.line), Some(4));
    }

    #[test]
    fn ruby_symbols() {
        let src = "require \"json\"\nVERSION = \"1.0\"\n\nmodule Shop\n  class Cart < Base\n    attr_reader :items\n    MAX = 3\n\n    # Adds an item.\n    # Returns the total.\n    def add(item, qty = 1)\n      @items << item\n      total\n    end\n\n    def self.build = new\n    def total=(v); end\n  end\n\n  class Admin::User; end\nend\n\ndef helper; end\n";
        let parsed = parse_source(Lang::Ruby, src).unwrap();
        assert!(!parsed.has_errors);
        assert_eq!(
            names(&parsed),
            vec![
                ("VERSION".into(), SymbolKind::Constant),
                ("Shop".into(), SymbolKind::Module),
                ("Shop::Cart".into(), SymbolKind::Class),
                ("Shop::Cart::MAX".into(), SymbolKind::Constant),
                ("Shop::Cart::add".into(), SymbolKind::Method),
                ("Shop::Cart::build".into(), SymbolKind::Method),
                ("Shop::Cart::total=".into(), SymbolKind::Method),
                ("Shop::Admin::User".into(), SymbolKind::Class),
                ("helper".into(), SymbolKind::Function),
            ]
        );
        let add = &parsed.symbols[4];
        assert_eq!(add.signature, "def add(item, qty = 1)");
        assert!(add.body.is_some());
        // The comments above `add` belong to it, the blank line above them
        // does not.
        let start = symbol_start(&parsed, src, add);
        assert!(
            src[start..].starts_with("    # Adds"),
            "{:?}",
            &src[start..]
        );
        // A class name is an identifier, so its uses are found.
        let cart = identifier_occurrences(&parsed, src, "Cart");
        assert_eq!(cart.len(), 1);
    }

    #[test]
    fn ruby_constants_chains_and_attached_comments() {
        let src = "A = B = 1\nRSpec.describe do\n  C = 2\nend\n\n=begin\nDocs.\n=end\nclass K\n  sig { params(a: T.nilable(String)).void }\n  def f(a = %w[x (]); end # (\nend\n";
        let parsed = parse_source(Lang::Ruby, src).unwrap();
        assert!(!parsed.has_errors);
        let found = names(&parsed);
        assert_eq!(
            found,
            vec![
                ("A".into(), SymbolKind::Constant),
                ("K".into(), SymbolKind::Class),
                ("K::f".into(), SymbolKind::Method),
            ]
        );
        let k = &parsed.symbols[1];
        assert!(symbol_start(&parsed, src, k).eq(&src.find("=begin").unwrap()));
        let f = &parsed.symbols[2];
        let start = symbol_start(&parsed, src, f);
        assert!(src[start..].starts_with("  sig {"), "{:?}", &src[start..]);
    }

    #[test]
    fn gdscript_symbols() {
        let src = "class_name Player\nextends Node2D\n\nsignal hit(damage: int)\nconst SPEED := 300.0\nenum State { IDLE, RUN }\n@export var health := 10\n\n# Moves the player.\n@rpc\nfunc move(delta: float) -> void:\n\tposition.x += SPEED * delta\n\nclass Inventory:\n\tfunc add(item):\n\t\tpass\n";
        let parsed = parse_source(Lang::GdScript, src).unwrap();
        assert!(!parsed.has_errors);
        assert_eq!(
            names(&parsed),
            vec![
                ("hit".into(), SymbolKind::Function),
                ("SPEED".into(), SymbolKind::Constant),
                ("State".into(), SymbolKind::Enum),
                ("health".into(), SymbolKind::Variable),
                ("move".into(), SymbolKind::Function),
                ("Inventory".into(), SymbolKind::Class),
                ("Inventory::add".into(), SymbolKind::Method),
            ]
        );
        let mv = &parsed.symbols[4];
        assert_eq!(mv.signature, "func move(delta: float) -> void");
        assert!(mv.body.is_some());
        assert_eq!(parsed.symbols[0].signature, "signal hit(damage: int)");
        // The comment and annotation above `move` belong to it.
        let start = symbol_start(&parsed, src, mv);
        assert!(src[start..].starts_with("# Moves"), "{:?}", &src[start..]);
    }

    #[test]
    fn top_level_variables_are_symbols() {
        let js = "const fs = require('fs');\nexport const CARDS = [1, 2];\nlet handlers = {}, f = () => 1;\nvar old = 1;\nfunction g() { const local = 1; }\nconst { a, b } = obj;\n";
        for lang in [Lang::JavaScript, Lang::TypeScript] {
            let parsed = parse_source(lang, js).unwrap();
            assert_eq!(
                names(&parsed),
                vec![
                    ("CARDS".into(), SymbolKind::Constant),
                    ("handlers".into(), SymbolKind::Variable),
                    ("f".into(), SymbolKind::Function),
                    ("old".into(), SymbolKind::Variable),
                    ("g".into(), SymbolKind::Function),
                ],
                "{}",
                lang.name()
            );
            let cards = &parsed.symbols[0];
            assert_eq!(cards.signature, "const CARDS = [1, 2];");
            assert_eq!(
                &js[cards.start_byte..cards.end_byte],
                "export const CARDS = [1, 2];"
            );
        }

        let py = "import os\nMAX_SIZE = 10\n_PRIVATE = 1\ncache: dict = {}\n\ndef f():\n    local = 1\n\nclass A:\n    field = 1\n";
        let parsed = parse_source(Lang::Python, py).unwrap();
        assert_eq!(
            names(&parsed),
            vec![
                ("MAX_SIZE".into(), SymbolKind::Constant),
                ("_PRIVATE".into(), SymbolKind::Constant),
                ("cache".into(), SymbolKind::Variable),
                ("f".into(), SymbolKind::Function),
                ("A".into(), SymbolKind::Class),
            ]
        );

        let go = "package p\nconst Max = 3\nconst (\n\tA = iota\n\tB\n)\nvar Debug = false\nvar (\n\tx int\n)\nfunc f() { const local = 1; var v int }\n";
        let parsed = parse_source(Lang::Go, go).unwrap();
        assert_eq!(
            names(&parsed),
            vec![
                ("Max".into(), SymbolKind::Constant),
                ("A".into(), SymbolKind::Constant),
                ("B".into(), SymbolKind::Constant),
                ("Debug".into(), SymbolKind::Variable),
                ("x".into(), SymbolKind::Variable),
                ("f".into(), SymbolKind::Function),
            ]
        );
        // A lone spec takes its keyword along; one in a group does not.
        let max = &parsed.symbols[0];
        assert_eq!(&go[max.start_byte..max.end_byte], "const Max = 3");
        let a = &parsed.symbols[1];
        assert_eq!(&go[a.start_byte..a.end_byte], "A = iota");
    }

    /// `kind parent::name` of each symbol of `src`.
    fn listed(lang: Lang, src: &str) -> Vec<String> {
        let parsed = parse_source(lang, src).unwrap();
        assert!(!parsed.has_errors, "{src}");
        parsed
            .symbols
            .iter()
            .map(|s| format!("{} {}", s.kind.as_str(), s.qualified_name()))
            .collect()
    }

    #[test]
    fn functions_returning_pointers_and_references_are_symbols() {
        let c = "char *dup(const char *s);\nchar **split(const char *s);\nint (*handler)(int);\nstatic char **names(void) { return 0; }\n";
        assert_eq!(
            listed(Lang::C, c),
            ["function dup", "function split", "function names"]
        );
        let cpp = "class Buf {\npublic:\n    char* data() { return p; }\n    const char** names() { return q; }\n    char*& ref() { return p; }\n    char* decl();\n    Buf& decl2();\n    void (*cb)(int);\n    char* (*alloc)(int);\n    char* p; const char** q;\n};\nBuf& make();\nconst char** Buf::all() { return q; }\nchar*** deep();\nchar*& ns::Buf::far() { return p; }\n";
        assert_eq!(
            listed(Lang::Cpp, cpp),
            [
                "class Buf",
                "method Buf::data",
                "method Buf::names",
                "method Buf::ref",
                "method Buf::decl",
                "method Buf::decl2",
                "function make",
                "function all",
                "function deep",
                "function far",
            ]
        );
        // A variable built from arguments in a function body is no prototype.
        let cpp = "int f();\nint main() { char *s = g(); Buf b(s); char *t(s); return 0; }\n";
        assert_eq!(listed(Lang::Cpp, cpp), ["function f", "function main"]);
    }

    #[test]
    fn functions_held_by_fields_and_members_are_symbols() {
        let js = "class C {\n  state = {};\n  handle = () => { return 1; };\n  render() {}\n}\nexports.helper = function () { return 1; };\nC.prototype.extra = () => 1;\nmodule.exports = function () {};\nfunction f() { this.x = function () {}; }\n";
        assert_eq!(
            listed(Lang::JavaScript, js),
            [
                "class C",
                "method C::handle",
                "method C::render",
                "function helper",
                "function extra",
                "function f",
            ]
        );
        let ts = "class Svc {\n  private x = 1;\n  handle = async (e: Event): Promise<void> => {\n    return;\n  };\n  static make = function () { return 1; };\n}\n";
        assert_eq!(
            listed(Lang::TypeScript, ts),
            ["class Svc", "method Svc::handle", "method Svc::make"]
        );
        // The field takes its `;`, so replacing it leaves none behind.
        let parsed = parse_source(Lang::TypeScript, ts).unwrap();
        let handle = &parsed.symbols[1];
        assert!(ts[..handle.end_byte].ends_with("};"), "{handle:?}");
        assert_eq!(handle.end_line, 5);
        let body = handle.body.unwrap();
        assert_eq!(&ts[body.0..body.1], "{\n    return;\n  }");
    }

    #[test]
    fn csharp_properties_are_symbols() {
        let cs = "class A {\n    public int Count { get; private set; }\n    public string Name => \"a\";\n    int field;\n    void M() {}\n}\n";
        assert_eq!(
            listed(Lang::CSharp, cs),
            [
                "class A",
                "variable A::Count",
                "variable A::Name",
                "method A::M"
            ]
        );
    }

    #[test]
    fn symbol_query_stops_when_out_of_time() {
        let source = format!("function early() {{}}\n{}", "[".repeat(50_000));
        let lang = Lang::JavaScript;
        let mut parser = Parser::new();
        parser.set_language(&lang.grammar()).unwrap();
        let tree = parser.parse(&source, None).unwrap();

        let budget = Duration::from_millis(50);
        let started = Instant::now();
        let (symbols, incomplete) =
            extract_symbols(lang, tree.root_node(), &source, budget).unwrap();
        assert!(incomplete);
        // Generous for a busy CI runner, yet well under the full query, which
        // takes several seconds even without load.
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
        assert_eq!(symbols[0].name, "early");

        let parsed = parse_source(lang, "function f() {}\n").unwrap();
        assert!(!parsed.incomplete);
    }

    #[test]
    fn signature_stops_before_comments_above_the_body() {
        let src = "def f(a):  # why\n    # more\n    return a\n";
        let parsed = parse_source(Lang::Python, src).unwrap();
        assert_eq!(parsed.symbols[0].signature, "def f(a)");

        let src = "fn g() /* note */ {\n}\n";
        let parsed = parse_source(Lang::Rust, src).unwrap();
        assert_eq!(parsed.symbols[0].signature, "fn g()");

        // A body nested in a child keeps the header in front of it.
        let src = "const h = (a) => {\n  return a;\n};\n";
        let parsed = parse_source(Lang::JavaScript, src).unwrap();
        assert!(
            parsed.symbols[0].signature.contains("(a)"),
            "{:?}",
            parsed.symbols
        );
    }

    #[test]
    fn broken_source_degrades_gracefully() {
        let src = "fn ok() {}\nfn broken( {\nstruct After;\n";
        let parsed = parse_source(Lang::Rust, src).unwrap();
        assert!(parsed.has_errors);
        assert!(parsed.symbols.iter().any(|s| s.name == "ok"));
    }

    #[test]
    fn every_language_survives_broken_input() {
        let cases = [
            (Lang::Rust, "fn good() {}\nimpl X { fn half(&self", "good"),
            (
                Lang::Python,
                "def good():\n    pass\nclass Broken(:\n",
                "good",
            ),
            (Lang::JavaScript, "function good() {}\nclass { (\n", "good"),
            (
                Lang::TypeScript,
                "function good(): void {}\ninterface <\n",
                "good",
            ),
            (
                Lang::Tsx,
                "function good() { return <div />; }\nconst x = <span (\n",
                "good",
            ),
            (Lang::Go, "package p\nfunc good() {}\nfunc (\n", "good"),
            (
                Lang::C,
                "int good(void) { return 0; }\nint bad( {\n",
                "good",
            ),
            (Lang::Cpp, "void good() {}\nclass X { void half(\n", "good"),
            (Lang::Java, "class Good { void m() {} }\nclass {\n", "Good"),
            (
                Lang::CSharp,
                "class Good { void M() {} }\nclass {\n",
                "Good",
            ),
            (Lang::GdScript, "func good():\n\tpass\nfunc (:\n", "good"),
            (Lang::Ruby, "def good\nend\ndef bad(\n", "good"),
        ];
        for (lang, src, expected) in cases {
            let parsed = parse_source(lang, src).unwrap_or_else(|e| panic!("{}: {e}", lang.name()));
            assert!(parsed.has_errors, "{}: error not flagged", lang.name());
            assert!(
                parsed.symbols.iter().any(|s| s.name == expected),
                "{}: lost `{expected}` in {:?}",
                lang.name(),
                parsed.symbols
            );
        }
        // Degenerate inputs must not panic either.
        for lang in Lang::ALL {
            for src in ["", "\0\0\0", "{{{{{{", "\u{feff}é漢字"] {
                parse_source(lang, src).unwrap();
            }
        }
    }

    #[test]
    fn identifier_occurrences_skip_comments_and_strings() {
        let cases = [
            (
                Lang::Rust,
                "// load here\nfn load() {}\nfn main() { let s = \"load\"; load(); x.load; }\n",
                vec![2, 3, 3],
            ),
            (
                Lang::Python,
                "# load\ndef load():\n    pass\nload()\nobj.load()\ns = 'load'\n",
                vec![2, 4, 5],
            ),
            (
                Lang::JavaScript,
                "// load\nfunction load() {}\nload();\nobj.load();\nconst s = 'load';\n",
                vec![2, 3, 4],
            ),
            (
                Lang::TypeScript,
                "type load = number;\nlet x: load = 1; // load\n",
                vec![1, 2],
            ),
            (
                Lang::Go,
                "package p\n// load\nfunc load() {}\nfunc m() { load(); s := \"load\" }\n",
                vec![3, 4],
            ),
            (
                Lang::C,
                "/* load */\nint load(void);\nint main() { load(); char *s = \"load\"; }\n",
                vec![2, 3],
            ),
            (
                Lang::Cpp,
                "// load\nstruct A { void load(); };\nvoid A::load() {}\nvoid f(A a) { a.load(); }\n",
                vec![2, 3, 4],
            ),
            (
                Lang::Java,
                "class A {\n  // load\n  void load() {}\n  void f() { load(); String s = \"load\"; }\n}\n",
                vec![3, 4],
            ),
            (
                Lang::CSharp,
                "class A {\n  // load\n  void load() {}\n  void F() { load(); var s = \"load\"; }\n}\n",
                vec![3, 4],
            ),
            (
                Lang::GdScript,
                "# load\nfunc load():\n\tpass\nfunc f():\n\tload()\n\tobj.load()\n\tvar s = \"load\"\n",
                vec![2, 5, 6],
            ),
            (
                Lang::Ruby,
                "# load\ndef load\nend\nload\nobj.load(1)\ns = \"load\"\nt = :load\n",
                vec![2, 4, 5],
            ),
        ];
        for (lang, src, expected) in cases {
            let parsed = parse_source(lang, src).unwrap();
            let lines: Vec<usize> = identifier_occurrences(&parsed, src, "load")
                .iter()
                .map(|o| o.line)
                .collect();
            assert_eq!(lines, expected, "{}", lang.name());
        }
        let src = "fn loader() {}";
        let parsed = parse_source(Lang::Rust, src).unwrap();
        assert!(identifier_occurrences(&parsed, src, "load").is_empty());

        let src = "fn f() {\n    x.load(load);\n}\n";
        let parsed = parse_source(Lang::Rust, src).unwrap();
        let cols: Vec<_> = identifier_occurrences(&parsed, src, "load")
            .iter()
            .map(|o| (o.line, o.column))
            .collect();
        assert_eq!(cols, [(2, 6), (2, 11)]);
    }

    #[test]
    fn idents_round_trip_through_json_as_deltas() {
        let src = "fn a() { b(c) }\n";
        let parsed = parse_source(Lang::Rust, src).unwrap();
        assert_eq!(parsed.idents, [3, 9, 11]);
        let json = serde_json::to_string(&parsed).unwrap();
        assert!(json.contains("\"idents\":[3,6,2]"), "{json}");
        let back: ParsedFile = serde_json::from_str(&json).unwrap();
        assert_eq!(back.idents, parsed.idents);
    }

    #[test]
    fn symbol_start_includes_attached_lines() {
        let start_line = |lang, src: &str, name: &str| {
            let parsed = parse_source(lang, src).unwrap();
            let sym = parsed.symbols.iter().find(|s| s.name == name).unwrap();
            line_number(src, symbol_start(&parsed, src, sym))
        };
        let rust = "fn a() {}\n\n/// Doc.\n#[tool(\n    description = \"x\"\n)]\nfn b() {}\n";
        assert_eq!(start_line(Lang::Rust, rust, "b"), 3);
        let py = "x = f(\n    1,\n)\n\n@route(\n    '/a',\n)\ndef view():\n    pass\n";
        assert_eq!(start_line(Lang::Python, py, "view"), 5);
        // A call ending in `)` right above is code, not an attribute.
        let py = "x = f(\n    1,\n)\ndef g():\n    pass\n";
        assert_eq!(start_line(Lang::Python, py, "g"), 4);
        // Never reaches into the previous symbol, even without a blank line.
        let rust = "#[inline] fn a() {}\n#[cfg(test)]\nfn b() {}\n";
        assert_eq!(start_line(Lang::Rust, rust, "b"), 2);
    }

    #[test]
    fn symbol_start_never_takes_code_above_a_nested_symbol() {
        let start_line = |lang, src: &str, name: &str| {
            let parsed = parse_source(lang, src).unwrap();
            let sym = parsed.symbols.iter().find(|s| s.name == name).unwrap();
            line_number(src, symbol_start(&parsed, src, sym))
        };
        // A line ending in `)` below a decorated definition is not the end of
        // that decorator.
        let py = "@dataclass\nclass A:\n    x: int = field(default=0)\n    def m(self):\n        return self.x\n";
        assert_eq!(start_line(Lang::Python, py, "m"), 4);
        let py = "@route(\"/\")\ndef handler():\n    data = load()\n    def inner():\n        return data\n";
        assert_eq!(start_line(Lang::Python, py, "inner"), 4);
        let ts =
            "@Component({ selector: 'x' })\nclass Foo {\n  x = inject(Bar)\n  method() {}\n}\n";
        assert_eq!(start_line(Lang::TypeScript, ts, "method"), 4);
        // Code starting with `*` or `[` is neither a comment nor an attribute.
        let rust = "fn outer(x: &mut i32) {\n    *x = 1;\n    fn inner() {}\n}\n";
        assert_eq!(start_line(Lang::Rust, rust, "inner"), 3);
        let js = "function outer(x, y) {\n  [x, y] = [y, x];\n  const helper = () => {\n    return x;\n  };\n}\n";
        assert_eq!(start_line(Lang::JavaScript, js, "helper"), 3);
        // What is attached to a nested symbol still is.
        let py = "class A:\n    # About m.\n    @wraps(\n        f,\n    )\n    def m(self):\n        pass\n";
        assert_eq!(start_line(Lang::Python, py, "m"), 2);
        let rust = "impl A {\n    /// Doc.\n    #[inline]\n    fn m(&self) {}\n}\n";
        assert_eq!(start_line(Lang::Rust, rust, "m"), 2);
        let cs = "class A\n{\n    [Test]\n    void M() {}\n}\n";
        assert_eq!(start_line(Lang::CSharp, cs, "M"), 3);
        // Ruby's `@x` is an instance variable, not a decorator.
        let rb = "class A\n  @x = g(1)\n  def h\n  end\nend\n";
        assert_eq!(start_line(Lang::Ruby, rb, "h"), 3);
    }

    #[test]
    fn symbol_start_takes_a_block_comment_whole() {
        let start_line = |lang, src: &str, name: &str| {
            let parsed = parse_source(lang, src).unwrap();
            let sym = parsed.symbols.iter().find(|s| s.name == name).unwrap();
            line_number(src, symbol_start(&parsed, src, sym))
        };
        let java = "class A {\n    int x = 1;\n    /**\n     * Doc.\n     */\n    void m() {}\n}\n";
        assert_eq!(start_line(Lang::Java, java, "m"), 3);
        let c = "int x;\n/* One line. */\nvoid f(void) {}\n";
        assert_eq!(start_line(Lang::C, c, "f"), 2);
        // A comment after code on its line belongs to that code.
        let c = "/* Unrelated. */\nint x; /* note */\nvoid f(void) {}\n";
        assert_eq!(start_line(Lang::C, c, "f"), 3);
    }

    #[test]
    fn symbol_start_stops_at_other_code_on_its_line() {
        let start = |lang, src: &str, name: &str| {
            let parsed = parse_source(lang, src).unwrap();
            let sym = parsed.symbols.iter().find(|s| s.name == name).unwrap();
            let start = symbol_start(&parsed, src, sym);
            assert!(start <= sym.end_byte, "{name} starts after its end");
            src[start..].to_string()
        };
        assert_eq!(
            start(Lang::Rust, "struct A; struct B;\n", "B"),
            "struct B;\n"
        );
        assert_eq!(
            start(Lang::JavaScript, "const k = 1; function f() {}\n", "f"),
            "function f() {}\n"
        );
        // Indentation alone is not other code.
        assert_eq!(
            start(Lang::Rust, "impl P {\n    fn m(&self) {}\n}\n", "m"),
            "    fn m(&self) {}\n}\n"
        );
        // Only a prefix on the definition's own line belongs to it.
        assert_eq!(
            start(Lang::Go, "package p\n\ntype (\n\tT int\n)\n", "T"),
            "\tT int\n)\n"
        );
        assert_eq!(
            start(Lang::Go, "package p\n\ntype ( T int; U int )\n", "U"),
            "U int )\n"
        );
    }

    #[test]
    fn headers_fall_back_to_cpp() {
        let path = Path::new("x.h");
        let c = parse_path(path, "struct point { int x; };\nint add(int a, int b);\n").unwrap();
        assert_eq!(c.lang, Lang::C);

        let src = "namespace n {\nclass Foo {\npublic:\n  int bar() { return 1; }\n};\n}\n";
        let cpp = parse_path(path, src).unwrap();
        assert_eq!(cpp.lang, Lang::Cpp);
        assert!(!cpp.has_errors);
        let bar = cpp.symbols.iter().find(|s| s.name == "bar").unwrap();
        assert_eq!(bar.qualified_name(), "n::Foo::bar");

        // Only `.h` is ambiguous.
        assert_eq!(parse_path(Path::new("x.c"), src).unwrap().lang, Lang::C);
    }

    #[test]
    fn a_c_header_with_a_mistake_of_its_own_stays_c() {
        // The C parser finds `add` but trips on the stray brace; nothing in the
        // file is C++, so a second parse could not do better.
        let src = "int add(int a, int b);\n}\n";
        let parsed = parse_path(Path::new("x.h"), src).unwrap();
        assert_eq!(parsed.lang, Lang::C);
        assert!(parsed.has_errors);
        assert!(parsed.symbols.iter().any(|s| s.name == "add"));
    }

    #[test]
    fn unsupported_extension_is_an_error() {
        let err = parse_path(Path::new("notes.txt"), "hi").unwrap_err();
        assert!(matches!(err, ParseError::UnsupportedLanguage(_)));
    }

    #[test]
    fn line_number_safe_on_char_boundary_and_out_of_bounds() {
        let text = "a\n🦀\nb\n";
        assert_eq!(line_number(text, 0), 1);
        assert_eq!(line_number(text, 2), 2);
        // Byte 3 is inside '🦀' (4-byte UTF-8 starting at byte 2).
        assert_eq!(line_number(text, 3), 2);
        assert_eq!(line_number(text, 100), 4);
    }

    #[test]
    fn brackets_ignores_double_slash_comments() {
        assert!(brackets(Lang::Rust, "#[inline] // (open").1);
        assert!(brackets(Lang::Rust, "#[inline] // )close").1);
    }
}

#[cfg(test)]
mod lua_tests {
    use super::*;

    #[test]
    fn lua_symbols_ranges_and_references() {
        let source = "--[=[ module docs\nmore docs\n]=]\nlocal M = { run = function(x) return x end }\nlocal function helper(x)\n  local function inner() return x end\n  return inner()\nend\nfunction M:go(x) return helper(x) end\nM.stop = function() return helper(0) end\n-- helper ignored\nlocal text = [==[helper]==]\nhelper(1)\n";
        let parsed = parse_source(Lang::Lua, source).unwrap();
        assert!(!parsed.has_errors);
        let names: Vec<_> = parsed
            .symbols
            .iter()
            .map(|s| (s.name.as_str(), s.parent.as_deref()))
            .collect();
        assert_eq!(
            names,
            [
                ("M", None),
                ("run", Some("M")),
                ("helper", None),
                ("inner", Some("helper")),
                ("go", Some("M")),
                ("stop", Some("M")),
                ("text", None)
            ]
        );
        let m = &parsed.symbols[0];
        assert_eq!(symbol_start(&parsed, source, m), 0);
        let helper = &parsed.symbols[2];
        assert_eq!(helper.signature, "local function helper(x)");
        assert!(source[helper.start_byte..helper.end_byte].ends_with("end"));
        let go = &parsed.symbols[4];
        assert_eq!(go.kind, SymbolKind::Method);
        assert_eq!(go.signature, "function M:go(x)");
        let refs = identifier_occurrences(&parsed, source, "helper");
        assert_eq!(refs.len(), 4);
        assert_eq!(Lang::Lua.index(), 12);
        assert_eq!(Lang::from_path(Path::new("x.LUA")), Some(Lang::Lua));
        assert_eq!(Lang::from_path(Path::new("x.luau")), None);
    }

    #[test]
    fn lua_broken_source_and_comment_boundaries() {
        let broken =
            parse_source(Lang::Lua, "local function good() end\nfunction broken(\n").unwrap();
        assert!(broken.has_errors);
        assert!(broken.symbols.iter().any(|s| s.name == "good"));
        for prefix in [
            "local s = [=[\n-- not docs\n]=]\n",
            "print(1) -- trailing\n",
        ] {
            let source = format!("{prefix}function next() end\n");
            let parsed = parse_source(Lang::Lua, &source).unwrap();
            let sym = parsed.symbols.iter().find(|s| s.name == "next").unwrap();
            assert_eq!(symbol_start(&parsed, &source, sym), prefix.len());
        }
        let source = "local a, b = 1, 2\nlocal f = function() end\nlocal VALUE <const> = 42\n";
        let parsed = parse_source(Lang::Lua, source).unwrap();
        assert_eq!(
            parsed
                .symbols
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["f", "VALUE"]
        );
        assert_eq!(parsed.symbols[0].kind, SymbolKind::Function);
    }
}

#[cfg(test)]
mod php_tests {
    use super::*;

    #[test]
    fn php_symbols_namespaces_and_members() {
        let src = "<?php namespace Acme\\Shop; function make() {} #[Example] class Cart { public const LIMIT = 3; public $items; private $secret; protected function add() {} public function list() {} } interface Store {} trait Logs {} ?>";
        let parsed = parse_source(Lang::Php, src).unwrap();
        assert!(!parsed.has_errors);
        let values: Vec<_> = parsed
            .symbols
            .iter()
            .map(|s| (s.name.as_str(), s.kind, s.parent.as_deref()))
            .collect();
        assert!(values.contains(&("Acme::Shop", SymbolKind::Module, None)));
        assert!(values.contains(&("make", SymbolKind::Function, Some("Acme::Shop"))));
        assert!(values.contains(&("Cart", SymbolKind::Class, Some("Acme::Shop"))));
        assert!(values.contains(&("LIMIT", SymbolKind::Constant, Some("Acme::Shop::Cart"))));
        assert!(values.contains(&("items", SymbolKind::Variable, Some("Acme::Shop::Cart"))));
        assert!(values.contains(&("add", SymbolKind::Method, Some("Acme::Shop::Cart"))));
        assert!(values.contains(&("Store", SymbolKind::Interface, Some("Acme::Shop"))));
        assert!(values.contains(&("Logs", SymbolKind::Trait, Some("Acme::Shop"))));
    }

    #[test]
    fn php_broken_and_mixed_html_source_survive() {
        let src = "<h1>before</h1><?php function good() {} function broken( { ?>tail";
        let parsed = parse_source(Lang::Php, src).unwrap();
        assert!(parsed.has_errors);
        assert!(parsed.symbols.iter().any(|s| s.name == "good"));
    }

    #[test]
    fn php_identifiers_skip_comments_and_strings() {
        let src = "<?php $obj->run(); // run\n echo 'run'; $obj->field; Foo::make();";
        let parsed = parse_source(Lang::Php, src).unwrap();
        let refs = identifier_occurrences(&parsed, src, "run");
        assert_eq!(refs.len(), 1);
        assert!(identifier_occurrences(&parsed, src, "field").len() == 1);
        assert!(identifier_occurrences(&parsed, src, "make").len() == 1);
    }
}

#[cfg(test)]
mod kotlin_tests {
    use super::*;

    #[test]
    fn kotlin_symbols_bodies_and_identifiers() {
        let source = "package demo\ninterface Named {\n fun name(): String\n}\nobject Registry {\n val count = 1\n}\nclass Greeter { private val secret = 1\n fun greet(): String = \"hello\"\n}\ntypealias Label = String\nfun main() { Greeter().greet() }\n// greet\nval text = \"greet\"\n";
        let parsed = parse_source(Lang::Kotlin, source).unwrap();
        assert!(
            !parsed.has_errors,
            "{:?}",
            first_syntax_error(Lang::Kotlin, source)
        );
        for (name, kind, parent) in [
            ("Named", SymbolKind::Interface, None),
            ("Registry", SymbolKind::Class, None),
            ("count", SymbolKind::Variable, Some("Registry")),
            ("greet", SymbolKind::Method, Some("Greeter")),
            ("Label", SymbolKind::Type, None),
        ] {
            assert!(
                parsed
                    .symbols
                    .iter()
                    .any(|s| s.name == name && s.kind == kind && s.parent.as_deref() == parent),
                "{name}: {:?}",
                parsed.symbols
            );
        }
        assert_eq!(identifier_occurrences(&parsed, source, "greet").len(), 2);
        assert!(
            parsed
                .symbols
                .iter()
                .find(|s| s.name == "greet")
                .unwrap()
                .body
                .is_some()
        );
        for extension in ["kt", "kts", "KT", "KTS"] {
            assert_eq!(
                Lang::from_path(Path::new(&format!("main.{extension}"))),
                Some(Lang::Kotlin)
            );
        }
        assert!(
            parse_source(Lang::Kotlin, "fun broken( {")
                .unwrap()
                .has_errors
        );
    }
}

#[cfg(test)]
mod swift_tests {
    use super::*;

    #[test]
    fn swift_symbols_bodies_and_identifiers() {
        let source = "protocol Named { func greet(_ name: String) -> String }\nclass Greeter: Named {\n let title = \"greet\"\n func greet(_ name: String) -> String { return name }\n var count: Int { return 1 }\n}\nstruct Point { var x: Int }\nenum Choice { case first }\nextension Greeter { func extra() {} }\ntypealias Alias = Greeter\nfunc main() { let value: Greeter = Greeter(); value.greet(\"Swift\") }\n// greet Greeter\n";
        let parsed = parse_source(Lang::Swift, source).unwrap();
        assert!(
            !parsed.has_errors,
            "{:?}",
            first_syntax_error(Lang::Swift, source)
        );
        let symbols: Vec<_> = parsed
            .symbols
            .iter()
            .map(|s| (s.qualified_name(), s.kind))
            .collect();
        assert_eq!(
            symbols,
            vec![
                ("Named".into(), SymbolKind::Interface),
                ("Named::greet".into(), SymbolKind::Method),
                ("Greeter".into(), SymbolKind::Class),
                ("Greeter::title".into(), SymbolKind::Variable),
                ("Greeter::greet".into(), SymbolKind::Method),
                ("Greeter::count".into(), SymbolKind::Variable),
                ("Point".into(), SymbolKind::Struct),
                ("Point::x".into(), SymbolKind::Variable),
                ("Choice".into(), SymbolKind::Enum),
                ("Greeter".into(), SymbolKind::Impl),
                ("Greeter::extra".into(), SymbolKind::Method),
                ("Alias".into(), SymbolKind::Type),
                ("main".into(), SymbolKind::Function),
                ("main::value".into(), SymbolKind::Variable),
            ]
        );
        assert_eq!(identifier_occurrences(&parsed, source, "greet").len(), 3);
        assert_eq!(identifier_occurrences(&parsed, source, "Greeter").len(), 5);
        for name in ["Greeter::greet", "Greeter::count", "main"] {
            let sym = parsed
                .symbols
                .iter()
                .find(|s| s.qualified_name() == name)
                .unwrap();
            let (start, end) = sym.body.unwrap();
            assert!(source[start..end].starts_with('{'));
        }
        assert_eq!(Lang::from_path(Path::new("main.SWIFT")), Some(Lang::Swift));
        assert_eq!(Lang::from_index(15), Some(Lang::Swift));
        assert!(
            parse_source(Lang::Swift, "func broken( {")
                .unwrap()
                .has_errors
        );
    }

    #[test]
    fn swift_attached_attributes_and_comments() {
        let source =
            "/// Documentation\r\n@discardableResult\r\nfunc answer() -> Int { return 1 }\r\n";
        let parsed = parse_source(Lang::Swift, source).unwrap();
        assert!(!parsed.has_errors);
        let sym = &parsed.symbols[0];
        assert_eq!(sym.name, "answer");
        assert_eq!(symbol_start(&parsed, source, sym), 0);
        assert!(source[sym.start_byte..sym.end_byte].starts_with("@discardableResult"));
    }
}

#[cfg(test)]
mod dart_tests {
    use super::*;

    #[test]
    fn dart_symbols_bodies_and_identifiers() {
        let source = "typedef Callback = int Function(int);\nmixin Named { String get label => 'name'; }\nenum Color { red, blue }\nextension Words on String { int size() => length; }\nclass Greeter {\n final String _title;\n Greeter(this._title);\n Greeter.named() : _title = 'greet';\n factory Greeter.make() { return Greeter('hi'); }\n String greet(String name) { return name; }\n int get count => 1;\n set count(int value) {}\n}\nint answer() => 42;\n// greet\nconst text = 'greet';\nvoid main() { Greeter('hi').greet('you'); }\n";
        let parsed = parse_source(Lang::Dart, source).unwrap();
        assert!(
            !parsed.has_errors,
            "{:?}",
            first_syntax_error(Lang::Dart, source)
        );
        let symbols: Vec<_> = parsed
            .symbols
            .iter()
            .map(|s| (s.qualified_name(), s.kind))
            .collect();
        for (name, kind) in [
            ("Callback", SymbolKind::Type),
            ("Named", SymbolKind::Trait),
            ("Color", SymbolKind::Enum),
            ("Words", SymbolKind::Impl),
            ("Greeter", SymbolKind::Class),
            ("Greeter::_title", SymbolKind::Variable),
            ("Greeter::Greeter", SymbolKind::Method),
            ("Greeter::named", SymbolKind::Method),
            ("Greeter::make", SymbolKind::Method),
            ("Greeter::greet", SymbolKind::Method),
            ("Greeter::count", SymbolKind::Method),
            ("answer", SymbolKind::Function),
            ("text", SymbolKind::Variable),
        ] {
            assert!(
                symbols.contains(&(name.to_string(), kind)),
                "missing {name}: {symbols:?}"
            );
        }
        let greet = parsed.symbols.iter().find(|s| s.name == "greet").unwrap();
        let (start, end) = greet.body.unwrap();
        assert_eq!(&source[start..end], "{ return name; }");
        assert_eq!(identifier_occurrences(&parsed, source, "greet").len(), 2);
        assert_eq!(Lang::from_path(Path::new("main.DART")), Some(Lang::Dart));
        assert_eq!(Lang::from_index(16), Some(Lang::Dart));
        assert!(
            parse_source(Lang::Dart, "class Broken { int f( {")
                .unwrap()
                .has_errors
        );
    }

    #[test]
    fn dart_attached_docs_annotations_and_field_ranges() {
        let source = "/// Tài liệu.\r\n@deprecated\r\nint answer() {\r\n return 1;\r\n}\r\nclass Vault {\r\n final int _key = 1;\r\n}\r\n";
        let parsed = parse_source(Lang::Dart, source).unwrap();
        assert!(!parsed.has_errors);
        assert_eq!(symbol_start(&parsed, source, &parsed.symbols[0]), 0);
        let field = parsed.symbols.iter().find(|s| s.name == "_key").unwrap();
        assert_eq!(
            source[field.start_byte..field.end_byte].trim(),
            "final int _key = 1;"
        );
    }
}

#[cfg(test)]
mod review_shape_tests {
    use super::*;

    #[test]
    fn grouped_properties_and_constants_have_distinct_ranges() {
        for (lang, source, expected) in [
            (
                Lang::Php,
                "<?php class C { public int $x = 1, $y = 2; const A = 1, B = 2; }",
                vec![
                    ("x", "$x = 1"),
                    ("y", "$y = 2"),
                    ("A", "A = 1"),
                    ("B", "B = 2"),
                ],
            ),
            (
                Lang::Swift,
                "class C { var x: Int = 1, y = 2\n}",
                vec![("x", "x: Int = 1"), ("y", "y = 2")],
            ),
        ] {
            let parsed = parse_source(lang, source).unwrap();
            assert!(!parsed.has_errors);
            for (name, text) in expected {
                let sym = parsed.symbols.iter().find(|s| s.name == name).unwrap();
                assert_eq!(sym.parent.as_deref(), Some("C"));
                assert_eq!(
                    &source[symbol_start(&parsed, source, sym)..sym.end_byte],
                    text
                );
                let replaced = format!(
                    "{}{}{}",
                    &source[..sym.start_byte],
                    text.replace('1', "3").replace('2', "4"),
                    &source[sym.end_byte..]
                );
                let updated = parse_source(lang, &replaced).unwrap();
                assert!(!updated.has_errors, "{replaced}");
                assert_eq!(names(&updated), names(&parsed));
            }
        }
    }

    fn names(parsed: &ParsedFile) -> Vec<String> {
        parsed.symbols.iter().map(Symbol::qualified_name).collect()
    }

    #[test]
    fn php_namespace_styles_have_identical_ownership() {
        let semicolon =
            "<?php namespace Acme\\Shop; class Cart { function add() {} } function make() {}";
        let bracketed =
            "<?php namespace Acme\\Shop { class Cart { function add() {} } function make() {} }";
        let a = parse_source(Lang::Php, semicolon).unwrap();
        let b = parse_source(Lang::Php, bracketed).unwrap();
        assert!(!a.has_errors && !b.has_errors);
        assert_eq!(names(&a), names(&b));
        assert_eq!(
            names(&a),
            [
                "Acme::Shop",
                "Acme::Shop::Cart",
                "Acme::Shop::Cart::add",
                "Acme::Shop::make"
            ]
        );
    }

    #[test]
    fn swift_special_members_have_stable_names_and_bodies() {
        let source = "class C { init() { work() }\n deinit { work() }\n subscript(i: Int) -> Int { return i }\n}";
        let parsed = parse_source(Lang::Swift, source).unwrap();
        assert!(!parsed.has_errors);
        assert_eq!(
            names(&parsed),
            ["C", "C::init", "C::deinit", "C::subscript"]
        );
        for sym in parsed.symbols.iter().skip(1) {
            assert_eq!(sym.kind, SymbolKind::Method);
            let (start, end) = sym.body.unwrap();
            assert!(source[start..end].starts_with('{'));
            assert!(!sym.signature.contains("work()"));
        }
    }

    #[test]
    fn kotlin_companions_own_their_members() {
        let source = "class C {\n companion object {\n fun make() {}\n }\n}\nclass D {\n companion object Factory {\n fun build() {}\n }\n}\n";
        let parsed = parse_source(Lang::Kotlin, source).unwrap();
        assert!(!parsed.has_errors);
        assert_eq!(
            names(&parsed),
            [
                "C",
                "C::Companion",
                "C::Companion::make",
                "D",
                "D::Factory",
                "D::Factory::build"
            ]
        );
        for sym in parsed
            .symbols
            .iter()
            .filter(|s| matches!(s.name.as_str(), "Companion" | "Factory"))
        {
            assert_eq!(sym.kind, SymbolKind::Class);
            assert!(sym.body.is_some());
        }
        for sym in parsed
            .symbols
            .iter()
            .filter(|s| matches!(s.name.as_str(), "make" | "build"))
        {
            assert_eq!(sym.kind, SymbolKind::Method);
        }
    }

    #[test]
    fn escaped_names_and_occurrences_use_content_offsets() {
        for (lang, source, name) in [
            (
                Lang::Kotlin,
                "class `Owner` {\n fun `when`() {}\n}\nfun caller() { value.`when`() }",
                "when",
            ),
            (
                Lang::Swift,
                "class `Owner` { func `repeat`() {} }\nfunc caller() { value.`repeat`() }",
                "repeat",
            ),
            (
                Lang::Kotlin,
                "class `Owner` {\n fun `has space`() {}\n}\nfun caller() { value.`has space`() }",
                "has space",
            ),
        ] {
            let parsed = parse_source(lang, source).unwrap();
            assert!(!parsed.has_errors);
            assert!(
                parsed
                    .symbols
                    .iter()
                    .any(|s| s.name == name && s.parent.as_deref() == Some("Owner"))
            );
            let occurrences = identifier_occurrences(&parsed, source, name);
            assert_eq!(occurrences.len(), 2, "{lang:?}: {name}");
            for occurrence in occurrences {
                assert_eq!(
                    &source[occurrence.start_byte - 1..occurrence.start_byte],
                    "`"
                );
                assert_eq!(
                    &source[occurrence.start_byte..occurrence.start_byte + name.len()],
                    name
                );
            }
            if name.contains(' ') {
                assert!(identifier_occurrences(&parsed, source, "has").is_empty());
            }
        }
    }
}

#[cfg(test)]
mod dart_directive_tests {
    use super::*;

    #[test]
    fn directives_use_ast_nodes_and_ignore_comments_and_strings() {
        let source = "/* library fake; part 'fake.dart'; */\nlibrary foo /* gap */ . bar;\npart 'one.dart';\npart r'two.dart';\n// part 'comment.dart';\nconst text = \"part 'string.dart';\";\n";
        let directives = dart_directives(source);
        assert_eq!(directives.library.as_deref(), Some("foo.bar"));
        assert_eq!(directives.parts, ["one.dart", "two.dart"]);
        assert_eq!(directives.part_of, None);
        assert_eq!(
            dart_directives("part of foo.bar;").part_of,
            Some(("foo.bar".into(), false))
        );
        assert_eq!(
            dart_directives("part of 'root.dart';").part_of,
            Some(("root.dart".into(), true))
        );
        assert_eq!(
            dart_directives("// part of fake;\nconst text = 'part of fake;';").part_of,
            None
        );
    }

    #[test]
    fn directives_skip_dynamic_escaped_and_invalid_uris() {
        for source in [
            "part '$name.dart';",
            "part 'a\\nb.dart';",
            "part 'broken.dart'",
            "part of '$name.dart';",
        ] {
            let directives = dart_directives(source);
            assert!(directives.parts.is_empty(), "{source}: {directives:?}");
            assert!(directives.part_of.is_none(), "{source}: {directives:?}");
        }
        assert_eq!(dart_directives("library;").library, None);
    }
}
