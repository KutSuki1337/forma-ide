//! Offline per-buffer syntax and source declaration indexing. No project
//! imports, code execution, macro expansion, LSP or type inference.
#![forbid(unsafe_code)]
pub mod folds;
pub mod highlight;
mod python;
mod rust;
pub use python::local_definition::next_use::{python_next_local_use, NextUseReply, NextUseResult};
pub use python::local_definition::{
    python_local_definition, BindingKind, DefinitionError, DefinitionRange, DefinitionReply,
    DefinitionResult, NoDefinition,
};
pub use rust::local_definition::rust_local_definition;
use serde::Serialize;
use std::{
    fmt,
    ops::Range,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

pub const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_TOKENS: usize = 65_536;
const MAX_DEPTH: usize = 128;
const MAX_SYMBOLS: usize = 8192;
const MAX_NAMES_TOTAL: usize = 1024 * 1024;
const MAX_NAME: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    C,
    Cpp,
}
impl Language {
    /// Only languages with an actual structure backend may request it.
    pub const fn supports_structure(self) -> bool {
        matches!(self, Self::Rust | Self::Python)
    }
    pub fn from_worker_arg(name: &str) -> Option<Self> {
        Some(match name {
            "rust" => Self::Rust,
            "python" => Self::Python,
            "javascript" => Self::JavaScript,
            "typescript" => Self::TypeScript,
            "c" => Self::C,
            "cpp" => Self::Cpp,
            _ => return None,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct LanguageInfo {
    pub id: Language,
    pub extensions: &'static [&'static str],
    pub parser: &'static str,
    pub features: &'static [&'static str],
    pub limitations: &'static [&'static str],
}
pub const LANGUAGES: &[LanguageInfo] = &[
    LanguageInfo {
        id: Language::Rust,
        extensions: &["rs"],
        parser: "syn 2.0.119",
        features: &[
            "syntax-diagnostics",
            "declarations",
            "qualified-name-lookup",
            "identifier-ranges",
            "lexical-highlight",
            "lexical-folding",
        ],
        limitations: &[
            "no-expansion",
            "no-cfg-evaluation",
            "no-type-checker",
            "single-buffer-only",
        ],
    },
    LanguageInfo {
        id: Language::Python,
        extensions: &["py", "pyi", "pyw"],
        parser: "RustPython parser 0.4.0",
        features: &[
            "syntax-diagnostics",
            "declarations",
            "qualified-name-lookup",
            "identifier-ranges",
            "lexical-highlight",
            "lexical-folding",
        ],
        limitations: &[
            "no-import-resolution",
            "no-type-checker",
            "single-buffer-only",
        ],
    },
    LanguageInfo {
        id: Language::JavaScript,
        extensions: &["js", "mjs", "cjs"],
        parser: "none (Forma ECMAScript lexical scanner)",
        features: &["lexical-highlight"],
        limitations: &[
            "no-syntax-analysis",
            "no-semantic-analysis",
            "no-declarations-or-folds",
            "no-jsx",
            "partial-on-ambiguous-slash",
            "single-buffer-only",
        ],
    },
    LanguageInfo {
        id: Language::TypeScript,
        extensions: &["ts", "mts", "cts"],
        parser: "none (Forma ECMAScript lexical scanner with TypeScript keywords)",
        features: &["lexical-highlight"],
        limitations: &[
            "no-syntax-analysis",
            "no-semantic-analysis",
            "no-declarations-or-folds",
            "no-tsx",
            "partial-on-ambiguous-slash-or-angle-assertion",
            "single-buffer-only",
        ],
    },
    LanguageInfo {
        id: Language::C,
        extensions: &["c"],
        parser: "none (Forma C23 lexical scanner)",
        features: &["lexical-highlight"],
        limitations: &[
            "no-syntax-analysis",
            "no-declarations-or-folds",
            "no-preprocessing-or-include-resolution",
            "no-trigraphs-or-gnu-whitespace-splices",
            "no-ambiguous-headers",
            "single-buffer-only",
        ],
    },
    LanguageInfo {
        id: Language::Cpp,
        extensions: &["cc", "cpp", "cxx", "hh", "hpp", "hxx"],
        parser: "none (Forma C++23 lexical scanner)",
        features: &["lexical-highlight"],
        limitations: &[
            "no-syntax-analysis",
            "no-declarations-or-folds",
            "no-preprocessing-or-include-resolution",
            "no-trigraphs-or-header-unit-analysis",
            "no-ambiguous-headers",
            "single-buffer-only",
        ],
    },
];
pub fn detect(path: &Path, first_line: &str) -> Option<Language> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        return LANGUAGES
            .iter()
            .find(|r| {
                // Uppercase .C is used for C++ by some tools and aliases .c
                // on some systems. Neither it nor .h selects a language.
                if r.id == Language::C {
                    ext == "c"
                } else {
                    r.extensions.iter().any(|e| ext.eq_ignore_ascii_case(e))
                }
            })
            .map(|r| r.id);
    }
    let shebang = first_line.split('\n').next()?.strip_prefix("#!")?;
    let mut parts = shebang.split_whitespace();
    let mut name = parts.next()?.rsplit(['/', '\\']).next()?;
    if name == "env" {
        name = parts.find(|s| !s.starts_with('-') && !s.contains('='))?;
    }
    let v = name.strip_prefix("python")?;
    if v.is_empty()
        || v.split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        Some(Language::Python)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Module,
    Function,
    AsyncFunction,
    Method,
    AsyncMethod,
    AssociatedFunction,
    Struct,
    Enum,
    Variant,
    Field,
    Union,
    Trait,
    Type,
    Const,
    Static,
    Macro,
    Class,
    Variable,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct Position {
    pub byte: u64,
    pub line: u32,
    pub column: u32,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct SourceRange {
    pub start: Position,
    pub end: Position,
}
#[derive(Debug, Serialize)]
pub struct Symbol {
    pub name: String,
    pub qualified: String,
    pub kind: Kind,
    pub name_range: SourceRange,
    pub declaration_range: SourceRange,
}
#[derive(Debug, Serialize)]
pub struct Diagnostic {
    pub code: &'static str,
    pub severity: &'static str,
    pub message: String,
    pub range: SourceRange,
}
#[derive(Debug, Serialize)]
pub struct Analysis {
    pub language: Language,
    pub symbols: Vec<Symbol>,
    pub diagnostics: Vec<Diagnostic>,
}
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Lookup<'a> {
    Found { symbol: &'a Symbol },
    Ambiguous { candidates: Vec<&'a Symbol> },
    NotFound,
}
impl Analysis {
    /// Declaration-name lookup in this buffer; not semantic reference resolution.
    pub fn lookup(&self, name: &str) -> Lookup<'_> {
        let sep = if self.language == Language::Rust {
            "::"
        } else {
            "."
        };
        let anchored = name.strip_prefix(sep);
        let name = anchored.unwrap_or(name);
        let qualified = anchored.is_some() || name.contains(sep);
        let found = self
            .symbols
            .iter()
            .filter(|s| {
                if qualified {
                    s.qualified == name
                } else {
                    s.name == name
                }
            })
            .collect::<Vec<_>>();
        match found.as_slice() {
            [] => Lookup::NotFound,
            [s] => Lookup::Found { symbol: s },
            _ => Lookup::Ambiguous { candidates: found },
        }
    }
    pub fn symbol_at(&self, byte: u64) -> Option<&Symbol> {
        self.symbols
            .iter()
            .filter(|s| {
                s.declaration_range.start.byte <= byte && byte < s.declaration_range.end.byte
            })
            .min_by_key(|s| s.declaration_range.end.byte - s.declaration_range.start.byte)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Limit(&'static str),
    Cancelled,
    NonNormalized,
    InvalidSpan,
    WorkerUnavailable,
    UnsupportedStructure,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Limit(s) => s,
            Self::Cancelled => "анализ отменён",
            Self::NonNormalized => "нужен текст буфера без BOM с нормализованными LF",
            Self::WorkerUnavailable => "процесс анализа не смог запустить рабочий поток",
            Self::UnsupportedStructure => {
                "для этого языка доступна только лексическая подсветка, без анализа и сворачивания"
            }
            Self::InvalidSpan => "парсер вернул смещение за пределами исходника",
        })
    }
}
impl std::error::Error for Error {}
fn active(c: &AtomicBool) -> Result<(), Error> {
    if c.load(Ordering::Relaxed) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

fn check_analysis_source(source: &str) -> Result<(), Error> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Error::Limit("анализ поддерживает до 1 МиБ UTF-8 за запрос"));
    }
    if source.starts_with('\u{feff}') || source.contains('\r') {
        return Err(Error::NonNormalized);
    }
    Ok(())
}

fn parse_on_bounded_stack<T: Send>(
    work: impl FnOnce() -> Result<T, Error> + Send,
) -> Result<T, Error> {
    // Per-request parser thread releases proc_macro2's thread-local source map.
    // It also gives recursive third-party parsers a predictable stack on every
    // platform. The IDE launches the whole analyzer in a separate process.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("forma-source-parser".into())
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, work)
            .map_err(|_| Error::WorkerUnavailable)?
            .join()
            .map_err(|_| Error::WorkerUnavailable)?
    })
}

struct Indexer<'a> {
    source: &'a str,
    lines: Vec<u32>,
    scalars: Vec<u32>,
    analysis: Analysis,
    names: usize,
    cancel: &'a AtomicBool,
}
impl<'a> Indexer<'a> {
    fn new(source: &'a str, language: Language, cancel: &'a AtomicBool) -> Self {
        let mut lines = vec![0];
        let mut scalars = Vec::with_capacity(source.len().min(32768));
        for (off, ch) in source.char_indices() {
            scalars.push(off as u32);
            if ch == '\n' {
                lines.push((off + 1) as u32);
            }
        }
        Self {
            source,
            lines,
            scalars,
            analysis: Analysis {
                language,
                symbols: vec![],
                diagnostics: vec![],
            },
            names: 0,
            cancel,
        }
    }
    fn pos(&self, byte: usize) -> Result<Position, Error> {
        if byte > self.source.len() || !self.source.is_char_boundary(byte) {
            return Err(Error::InvalidSpan);
        }
        let byte = byte as u32;
        let line = self.lines.partition_point(|n| *n <= byte) - 1;
        let first = self.lines[line];
        let col = self.scalars.partition_point(|n| *n < byte)
            - self.scalars.partition_point(|n| *n < first);
        Ok(Position {
            byte: u64::from(byte),
            line: line as u32 + 1,
            column: col as u32 + 1,
        })
    }
    fn range(&self, r: Range<usize>) -> Result<SourceRange, Error> {
        if r.end < r.start {
            return Err(Error::InvalidSpan);
        }
        Ok(SourceRange {
            start: self.pos(r.start)?,
            end: self.pos(r.end)?,
        })
    }
    fn add(
        &mut self,
        scope: &str,
        name: &str,
        kind: Kind,
        ident: Range<usize>,
        extent: Range<usize>,
    ) -> Result<String, Error> {
        active(self.cancel)?;
        if ident.start < extent.start || ident.end > extent.end || ident.is_empty() {
            return Err(Error::InvalidSpan);
        }
        let sep = if self.analysis.language == Language::Rust {
            "::"
        } else {
            "."
        };
        let size = name.len()
            + if scope.is_empty() {
                0
            } else {
                scope.len() + sep.len()
            };
        if size > MAX_NAME
            || self.analysis.symbols.len() >= MAX_SYMBOLS
            || self.names + size > MAX_NAMES_TOTAL
        {
            return Err(Error::Limit("превышен лимит индекса объявлений"));
        }
        let qualified = if scope.is_empty() {
            name.to_owned()
        } else {
            format!("{scope}{sep}{name}")
        };
        self.names += size;
        self.analysis.symbols.push(Symbol {
            name: name.to_owned(),
            qualified: qualified.clone(),
            kind,
            name_range: self.range(ident)?,
            declaration_range: self.range(extent)?,
        });
        Ok(qualified)
    }
    fn diagnose(
        &mut self,
        code: &'static str,
        message: &str,
        span: Range<usize>,
    ) -> Result<(), Error> {
        let text: String = message
            .chars()
            .filter(|c| !c.is_control())
            .take(240)
            .collect();
        self.analysis.diagnostics.push(Diagnostic {
            code,
            severity: "error",
            message: text,
            range: self.range(span)?,
        });
        Ok(())
    }
}

/// Positions are half-open UTF-8 bytes in the original normalized editor
/// buffer; line and Unicode-scalar column are 1-based for display. A parse
/// error yields genuine syntax diagnostics and no invented symbols.
pub fn analyze(language: Language, source: &str, cancel: &AtomicBool) -> Result<Analysis, Error> {
    active(cancel)?;
    if !language.supports_structure() {
        return Err(Error::UnsupportedStructure);
    }
    check_analysis_source(source)?;
    parse_on_bounded_stack(|| {
        let mut output = Indexer::new(source, language, cancel);
        match language {
            Language::Rust => rust::analyze(&mut output)?,
            Language::Python => python::analyze(&mut output)?,
            Language::JavaScript | Language::TypeScript | Language::C | Language::Cpp => {
                return Err(Error::UnsupportedStructure);
            }
        }
        active(cancel)?;
        Ok(output.analysis)
    })
}
