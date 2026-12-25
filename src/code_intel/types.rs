use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use crate::code_intel::span::{
    CodeIntelError, CodeIntelResult, Language, LineCol, LineIndex, TextSpan,
};

/// Deterministic 64-bit symbol identifier stable across incremental re-indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SymbolId(pub u64);

impl SymbolId {
    pub fn derive(file_path: &str, qualified_name: &str, kind: SymbolKind, start_line: usize) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(file_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(qualified_name.as_bytes());
        hasher.update(b"\0");
        hasher.update(kind.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(start_line.to_le_bytes());
        let digest = hasher.finalize();
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&digest[..8]);
        Self(u64::from_le_bytes(bytes))
    }
}

impl fmt::Display for SymbolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sym:{:016x}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Module,
    Namespace,
    Package,
    Struct,
    Class,
    Interface,
    Trait,
    Enum,
    EnumVariant,
    Union,
    Function,
    Method,
    Constructor,
    Field,
    Property,
    Constant,
    Static,
    Variable,
    TypeAlias,
    Macro,
    Table,
    View,
    Index,
    Trigger,
    Heading,
    SectionKey,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Module => "module",
            Self::Namespace => "namespace",
            Self::Package => "package",
            Self::Struct => "struct",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Trait => "trait",
            Self::Enum => "enum",
            Self::EnumVariant => "enum_variant",
            Self::Union => "union",
            Self::Function => "function",
            Self::Method => "method",
            Self::Constructor => "constructor",
            Self::Field => "field",
            Self::Property => "property",
            Self::Constant => "constant",
            Self::Static => "static",
            Self::Variable => "variable",
            Self::TypeAlias => "type_alias",
            Self::Macro => "macro",
            Self::Table => "table",
            Self::View => "view",
            Self::Index => "index",
            Self::Trigger => "trigger",
            Self::Heading => "heading",
            Self::SectionKey => "section_key",
        }
    }

    pub fn is_container(self) -> bool {
        matches!(
            self,
            Self::Module | Self::Namespace | Self::Struct | Self::Class | Self::Interface
                | Self::Trait | Self::Enum | Self::Union | Self::Table | Self::Heading | Self::SectionKey
        )
    }

    pub fn is_type_definition(self) -> bool {
        matches!(
            self,
            Self::Struct | Self::Class | Self::Interface | Self::Trait | Self::Enum
                | Self::Union | Self::TypeAlias | Self::Table | Self::View
        )
    }

    pub fn is_callable(self) -> bool {
        matches!(self, Self::Function | Self::Method | Self::Constructor | Self::Macro)
    }

    pub fn structural_weight(self) -> f64 {
        match self {
            Self::Trait | Self::Interface => 1.45,
            Self::Struct | Self::Class | Self::Enum | Self::Table => 1.35,
            Self::Function | Self::Method | Self::View => 1.15,
            Self::TypeAlias | Self::Macro | Self::Constructor => 1.05,
            Self::Module | Self::Namespace | Self::Package => 0.90,
            Self::Constant | Self::Static | Self::Index | Self::Trigger => 0.85,
            Self::Heading | Self::SectionKey => 0.70,
            Self::Field | Self::Property | Self::EnumVariant | Self::Variable | Self::Union => 0.65,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Public,
    Crate,
    Protected,
    PackagePrivate,
    Private,
}

impl Visibility {
    pub fn is_exported(self) -> bool {
        matches!(self, Self::Public | Self::Crate | Self::Protected)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamSpec {
    pub name: String,
    pub type_annotation: Option<String>,
    pub default_value: Option<String>,
    pub is_variadic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolDef {
    pub id: SymbolId,
    pub name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub visibility: Visibility,
    pub file_path: String,
    pub span: TextSpan,
    pub selection_span: TextSpan,
    pub signature: String,
    pub doc_summary: Option<String>,
    pub parent_id: Option<SymbolId>,
    pub parameters: Vec<ParamSpec>,
    pub return_type: Option<String>,
    pub attributes: Vec<String>,
}

impl SymbolDef {
    pub fn new(
        file_path: &str,
        name: impl Into<String>,
        qualified_name: impl Into<String>,
        kind: SymbolKind,
        visibility: Visibility,
        span: TextSpan,
        selection_span: TextSpan,
        signature: impl Into<String>,
    ) -> Self {
        let name = name.into();
        let qualified_name = qualified_name.into();
        let id = SymbolId::derive(file_path, &qualified_name, kind, span.start.line);
        Self {
            id,
            name,
            qualified_name,
            kind,
            visibility,
            file_path: file_path.to_string(),
            span,
            selection_span,
            signature: signature.into(),
            doc_summary: None,
            parent_id: None,
            parameters: Vec::new(),
            return_type: None,
            attributes: Vec::new(),
        }
    }

    pub fn with_doc(mut self, doc: Option<String>) -> Self {
        self.doc_summary = doc;
        self
    }

    pub fn with_parent(mut self, parent: Option<SymbolId>) -> Self {
        self.parent_id = parent;
        self
    }

    pub fn with_callable(mut self, params: Vec<ParamSpec>, return_type: Option<String>) -> Self {
        self.parameters = params;
        self.return_type = return_type;
        self
    }

    pub fn with_attrs(mut self, attrs: Vec<String>) -> Self {
        self.attributes = attrs;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKind {
    Call,
    TypeRef,
    Import,
    Inherit,
    Implement,
    FieldAccess,
    MacroInvoke,
    TableRef,
    DocLink,
}

impl RefKind {
    pub fn edge_weight(self) -> f64 {
        match self {
            Self::Inherit | Self::Implement => 2.2,
            Self::TypeRef => 1.6,
            Self::Call | Self::MacroInvoke | Self::TableRef => 1.3,
            Self::Import => 1.0,
            Self::FieldAccess => 0.8,
            Self::DocLink => 0.5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolRef {
    pub name: String,
    pub qualifier: Option<String>,
    pub kind: RefKind,
    pub file_path: String,
    pub span: TextSpan,
    pub enclosing_symbol: Option<SymbolId>,
}

impl SymbolRef {
    pub fn new(
        file_path: &str,
        name: impl Into<String>,
        kind: RefKind,
        span: TextSpan,
        enclosing_symbol: Option<SymbolId>,
    ) -> Self {
        Self {
            name: name.into(),
            qualifier: None,
            kind,
            file_path: file_path.to_string(),
            span,
            enclosing_symbol,
        }
    }

    pub fn with_qualifier(mut self, qualifier: Option<String>) -> Self {
        self.qualifier = qualifier;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportItem {
    pub original_name: String,
    pub local_alias: Option<String>,
}

impl ImportItem {
    pub fn effective_name(&self) -> &str {
        self.local_alias.as_deref().unwrap_or(&self.original_name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportDecl {
    pub raw_specifier: String,
    pub module_path: Vec<String>,
    pub items: Vec<ImportItem>,
    pub namespace_alias: Option<String>,
    pub is_wildcard: bool,
    pub is_relative: bool,
    pub relative_up: usize,
    pub span: TextSpan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineDiagnostic {
    pub message: String,
    pub span: TextSpan,
    pub is_warning: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOutline {
    pub file_path: String,
    pub language: Language,
    pub content_hash: String,
    pub byte_len: usize,
    pub line_count: usize,
    pub imports: Vec<ImportDecl>,
    pub definitions: Vec<SymbolDef>,
    pub references: Vec<SymbolRef>,
    pub diagnostics: Vec<OutlineDiagnostic>,
}

impl FileOutline {
    pub fn new(
        file_path: &str,
        language: Language,
        source: &str,
        line_count: usize,
        imports: Vec<ImportDecl>,
        definitions: Vec<SymbolDef>,
        references: Vec<SymbolRef>,
    ) -> Self {
        Self {
            file_path: file_path.to_string(),
            language,
            content_hash: Self::compute_sha256(source),
            byte_len: source.len(),
            line_count,
            imports,
            definitions,
            references,
            diagnostics: Vec::new(),
        }
    }

    pub fn compute_sha256(content: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(content.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    pub fn top_level_symbols(&self) -> Vec<&SymbolDef> {
        self.definitions.iter().filter(|d| d.parent_id.is_none()).collect()
    }

    pub fn children_of(&self, parent: SymbolId) -> Vec<&SymbolDef> {
        self.definitions.iter().filter(|d| d.parent_id == Some(parent)).collect()
    }

    pub fn find_by_name(&self, name: &str) -> Vec<&SymbolDef> {
        self.definitions
            .iter()
            .filter(|d| d.name == name || d.qualified_name == name)
            .collect()
    }

    pub fn enclosing_symbol_at_byte(&self, byte_pos: usize) -> Option<&SymbolDef> {
        self.definitions
            .iter()
            .filter(|d| d.span.contains_byte(byte_pos))
            .min_by_key(|d| d.span.end_byte.saturating_sub(d.span.start_byte))
    }
}
