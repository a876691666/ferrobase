//! Application-owned template registry and cached renderers.
//!
//! There is deliberately no global state: creating a [`TemplateRegistry`] owns
//! its function map and cache, so two applications in one process cannot leak
//! functions or templates into each other. The registry uses interior
//! mutability, so loading templates only needs `&self`; callers may still hold
//! it in a `mut` binding.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::ast::Parsed;
use crate::builtins::builtins;
use crate::error::TemplateError;
use crate::func::{Func, FuncMap};
use crate::glob::glob_match;
use crate::parser::parse;
use crate::render::RendererInner;
use crate::value::Value;

/// Template flavor.
///
/// [`TemplateKind::Text`] renders Go's `text/template` semantics verbatim.
///
/// [`TemplateKind::Html`] runs Go's `html/template` contextual analyzer as a
/// **load-time escape pass** (RFC 0005): literal text is rewritten (HTML
/// comments deleted, `<` escaped, JS/CSS comments removed) and every action
/// gets the escaper chain its static context requires (HTML, attribute,
/// RCDATA, URL, srcset, JS, CSS, comment), with branch contexts joined and the
/// root validated to end in text. A malformed or ambiguous template is
/// rejected with [`crate::TemplateError::Escape`] before any output is
/// written, like `html/template`.
///
/// [`Value::Html`] follows Go's content types: verbatim in text and RCDATA,
/// tag-stripped in attributes, URL-filtered and JS-escaped in those contexts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TemplateKind {
    /// Plain text; no escaping.
    #[default]
    Text,
    /// Go-style load-time contextual autoescaping; see the type documentation.
    Html,
}

impl TemplateKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Html => "html",
        }
    }
}

/// A parsed, reusable template.
///
/// Clones share the same parsed program and function snapshot; use
/// [`Renderer::ptr_eq`] to test cache identity.
#[derive(Clone)]
pub struct Renderer {
    inner: Arc<RendererInner>,
}

impl Renderer {
    /// Renders the template with `data` as the initial dot and `$`.
    ///
    /// Parse errors are reported here, not by `load_*`.
    pub fn render(&self, data: &Value) -> Result<String, TemplateError> {
        crate::render::render(&self.inner, data)
    }

    /// The kind recorded when the template was loaded.
    pub fn kind(&self) -> TemplateKind {
        self.inner.kind
    }

    /// Returns `true` when both renderers share the same cached program.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// A stable-in-process identity for the cached program.
    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.inner) as usize
    }

    /// The cache key used by the registry.
    pub fn source_key(&self) -> &str {
        &self.inner.source_key
    }

    /// Names defined by `define`/`block` plus file names registered by
    /// `load_files`/`load_fs`.
    pub fn template_names(&self) -> impl Iterator<Item = &str> {
        self.inner.program.templates.keys().map(String::as_str)
    }

    /// Returns `true` when loading failed and [`Renderer::render`] will return
    /// that deferred error.
    pub fn has_deferred_error(&self) -> bool {
        self.inner.deferred.is_some()
    }
}

struct RegistryState {
    funcs: FuncMap,
    cache: HashMap<String, Renderer>,
    generation: u64,
}

/// An application-owned template registry.
pub struct TemplateRegistry {
    state: Mutex<RegistryState>,
}

impl Default for TemplateRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TemplateRegistry {
    /// Creates a registry with the built-in function map.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RegistryState {
                funcs: builtins(),
                cache: HashMap::new(),
                generation: 0,
            }),
        }
    }

    /// Adds or replaces functions and invalidates cached renderers.
    ///
    /// Because renderers snapshot the function map, replacing a function only
    /// affects templates loaded after the call. Clearing the cache guarantees
    /// that reloading the same source observes the replacement.
    ///
    /// ```
    /// use ferrobase_template::{func, FuncMap, TemplateRegistry, Value};
    ///
    /// let registry = TemplateRegistry::new();
    /// registry.add_funcs(FuncMap::from([(
    ///     "upper".to_owned(),
    ///     func(|args: &[Value]| {
    ///         Ok(Value::Str(
    ///             args.first()
    ///                 .and_then(Value::as_str)
    ///                 .unwrap_or_default()
    ///                 .to_uppercase(),
    ///         ))
    ///     }),
    /// )]));
    /// let renderer = registry.load_string("{{upper .Name}}");
    /// let data = Value::Map([("Name".to_owned(), Value::Str("ada".into()))].into());
    /// assert_eq!(renderer.render(&data).unwrap(), "ADA");
    /// ```
    pub fn add_funcs(&self, funcs: FuncMap) {
        let mut state = self.lock();
        state.funcs.extend(funcs);
        state.cache.clear();
        state.generation = state.generation.wrapping_add(1);
    }

    /// Adds or replaces one function and invalidates cached renderers.
    pub fn add_func(&self, name: impl Into<String>, function: Func) {
        let mut state = self.lock();
        state.funcs.insert(name.into(), function);
        state.cache.clear();
        state.generation = state.generation.wrapping_add(1);
    }

    /// Returns a snapshot of the current function map.
    pub fn funcs(&self) -> FuncMap {
        self.lock().funcs.clone()
    }

    /// Drops every cached renderer.
    pub fn clear_cache(&self) {
        self.lock().cache.clear();
    }

    /// Loads a template from an in-memory string, caching it by source text.
    pub fn load_string(&self, source: &str) -> Renderer {
        self.load_string_with_kind(source, TemplateKind::Text)
    }

    /// Loads a template with an explicit [`TemplateKind`].
    ///
    /// [`TemplateKind::Html`] runs the load-time escape pass; see the type
    /// documentation. An escape failure is deferred to
    /// [`Renderer::render`] like a parse error, so `load_*` never fails.
    pub fn load_string_with_kind(&self, source: &str, kind: TemplateKind) -> Renderer {
        let key = format!("source:{}:{source}", kind.tag());
        if let Some(renderer) = self.lock().cache.get(&key).cloned() {
            return renderer;
        }
        let (funcs, generation) = {
            let state = self.lock();
            (state.funcs.clone(), state.generation)
        };
        let (program, deferred) = match parse(source) {
            Ok(program) => (program, None),
            Err(error) => (Parsed::default(), Some(error)),
        };
        let renderer = Self::make(program, deferred, kind, key.clone(), funcs);
        self.insert(key, generation, renderer.clone());
        renderer
    }

    /// Loads one or more files, caching by the path list.
    ///
    /// The first file supplies the root body (matching Go's `ParseFiles`). Every
    /// file is also registered under its base name so `template` actions can
    /// invoke it; `define` blocks from all files share one namespace.
    pub fn load_files(&self, paths: &[PathBuf]) -> Renderer {
        let key = format!(
            "files:{}",
            paths
                .iter()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
                .join("\u{1f}")
        );
        if let Some(renderer) = self.lock().cache.get(&key).cloned() {
            return renderer;
        }
        let (funcs, generation) = {
            let state = self.lock();
            (state.funcs.clone(), state.generation)
        };
        let renderer = if paths.is_empty() {
            Self::make(
                Parsed::default(),
                Some(TemplateError::load(
                    "load_files: no template files provided",
                )),
                TemplateKind::Text,
                key.clone(),
                funcs,
            )
        } else {
            let mut sources = Vec::with_capacity(paths.len());
            let mut deferred = None;
            for path in paths {
                match fs::read_to_string(path) {
                    Ok(source) => sources.push((display_name(path), source)),
                    Err(error) => {
                        deferred =
                            Some(TemplateError::load(format!("{}: {error}", path.display())));
                        break;
                    }
                }
            }
            if let Some(error) = deferred {
                Self::make(
                    Parsed::default(),
                    Some(error),
                    TemplateKind::Text,
                    key.clone(),
                    funcs,
                )
            } else {
                Self::build_sources(sources, TemplateKind::Text, key.clone(), funcs)
            }
        };
        self.insert(key, generation, renderer.clone());
        renderer
    }

    /// Loads files matched by `globs` under `root`, caching by root + globs.
    ///
    /// Patterns are matched against paths relative to `root`; `**` crosses
    /// directory separators, `*` and `?` do not. Matches are sorted before
    /// loading, so the first file (which supplies the root body) is
    /// deterministic.
    pub fn load_fs<P, G>(&self, root: P, globs: &[G]) -> Renderer
    where
        P: AsRef<Path>,
        G: AsRef<str>,
    {
        let root = root.as_ref().to_path_buf();
        let patterns = globs
            .iter()
            .map(|glob| glob.as_ref().to_owned())
            .collect::<Vec<_>>();
        let key = format!("fs:{}:{}", root.display(), patterns.join("\u{1f}"));
        if let Some(renderer) = self.lock().cache.get(&key).cloned() {
            return renderer;
        }
        let (funcs, generation) = {
            let state = self.lock();
            (state.funcs.clone(), state.generation)
        };
        let renderer = if patterns.is_empty() {
            Self::make(
                Parsed::default(),
                Some(TemplateError::load("load_fs: no glob patterns provided")),
                TemplateKind::Text,
                key.clone(),
                funcs,
            )
        } else {
            match collect_files(&root, &patterns) {
                Ok(files) if files.is_empty() => Self::make(
                    Parsed::default(),
                    Some(TemplateError::load(format!(
                        "load_fs: no files matched under {}",
                        root.display()
                    ))),
                    TemplateKind::Text,
                    key.clone(),
                    funcs,
                ),
                Ok(files) => {
                    let mut sources = Vec::with_capacity(files.len());
                    let mut deferred = None;
                    for path in files {
                        let name = path
                            .strip_prefix(&root)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        match fs::read_to_string(&path) {
                            Ok(source) => sources.push((name, source)),
                            Err(error) => {
                                deferred = Some(TemplateError::load(format!(
                                    "{}: {error}",
                                    path.display()
                                )));
                                break;
                            }
                        }
                    }
                    if let Some(error) = deferred {
                        Self::make(
                            Parsed::default(),
                            Some(error),
                            TemplateKind::Text,
                            key.clone(),
                            funcs,
                        )
                    } else {
                        Self::build_sources(sources, TemplateKind::Text, key.clone(), funcs)
                    }
                }
                Err(error) => Self::make(
                    Parsed::default(),
                    Some(error),
                    TemplateKind::Text,
                    key.clone(),
                    funcs,
                ),
            }
        };
        self.insert(key, generation, renderer.clone());
        renderer
    }

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn insert(&self, key: String, generation: u64, renderer: Renderer) {
        let mut state = self.lock();
        if state.generation == generation {
            state.cache.insert(key, renderer);
        }
    }

    /// Assembles a renderer, running the load-time escape pass for
    /// [`TemplateKind::Html`].
    ///
    /// Go runs the escape pass on the first `Execute`; Ferrobase runs it while
    /// loading and reports a failure through the deferred-error channel, so
    /// `load_*` still never fails and `render` reports the error before any
    /// output is written (RFC 0005 §3.1).
    fn make(
        program: Parsed,
        deferred: Option<TemplateError>,
        kind: TemplateKind,
        source_key: String,
        funcs: FuncMap,
    ) -> Renderer {
        let mut deferred = deferred;
        let escaped = if deferred.is_none() && kind == TemplateKind::Html {
            match crate::escape::escape_with_name(&program, "") {
                Ok(escaped) => Some(escaped),
                Err(error) => {
                    deferred = Some(TemplateError::from(error));
                    None
                }
            }
        } else {
            None
        };
        Renderer {
            inner: Arc::new(RendererInner {
                program,
                escaped,
                funcs,
                kind,
                deferred,
                source_key,
            }),
        }
    }

    fn build_sources(
        sources: Vec<(String, String)>,
        kind: TemplateKind,
        source_key: String,
        funcs: FuncMap,
    ) -> Renderer {
        let mut program = Parsed::default();
        let mut first = true;
        for (name, source) in sources {
            let parsed = match parse(&source) {
                Ok(parsed) => parsed,
                Err(TemplateError::Parse { line, message }) => {
                    return Self::make(
                        Parsed::default(),
                        Some(TemplateError::parse(line, format!("{name}: {message}"))),
                        kind,
                        source_key,
                        funcs,
                    );
                }
                Err(error) => {
                    return Self::make(Parsed::default(), Some(error), kind, source_key, funcs);
                }
            };
            if first {
                program.root = parsed.root.clone();
                first = false;
            }
            for (template_name, body) in parsed.templates {
                program.templates.insert(template_name, body);
            }
            for alias in aliases_for(&name) {
                program.templates.insert(alias, parsed.root.clone());
            }
        }
        Self::make(program, None, kind, source_key, funcs)
    }
}

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn aliases_for(name: &str) -> Vec<String> {
    let mut aliases = vec![name.to_owned()];
    if let Some(base) = Path::new(name).file_name() {
        let base = base.to_string_lossy().into_owned();
        if base != name {
            aliases.push(base);
        }
    }
    aliases
}

fn collect_files(root: &Path, patterns: &[String]) -> Result<Vec<PathBuf>, TemplateError> {
    if !root.is_dir() {
        return Err(TemplateError::load(format!(
            "load_fs: {} is not a directory",
            root.display()
        )));
    }
    let mut files = Vec::new();
    walk(root, root, patterns, &mut files)?;
    files.sort();
    Ok(files)
}

fn walk(
    root: &Path,
    directory: &Path,
    patterns: &[String],
    files: &mut Vec<PathBuf>,
) -> Result<(), TemplateError> {
    let entries = fs::read_dir(directory).map_err(|error| {
        TemplateError::load(format!("load_fs: {}: {error}", directory.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            TemplateError::load(format!("load_fs: {}: {error}", directory.display()))
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            TemplateError::load(format!("load_fs: {}: {error}", path.display()))
        })?;
        if file_type.is_dir() {
            walk(root, &path, patterns, files)?;
        } else if file_type.is_file() {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if patterns
                .iter()
                .any(|pattern| glob_match(pattern, &relative))
            {
                files.push(path);
            }
        }
    }
    Ok(())
}
