//! Function map types shared by the registry and renderer.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::TemplateError;
use crate::value::Value;

/// A template function.
///
/// Functions receive already-evaluated arguments and either return a
/// [`Value`] or an error. Returning [`TemplateError::message`] is the simplest
/// way for a user function to fail; the renderer attaches the call-site line.
pub type Func = Arc<dyn Fn(&[Value]) -> Result<Value, TemplateError> + Send + Sync>;

/// A map of template function names to implementations.
pub type FuncMap = BTreeMap<String, Func>;

/// Wraps a closure into a [`Func`].
pub fn func<F>(function: F) -> Func
where
    F: Fn(&[Value]) -> Result<Value, TemplateError> + Send + Sync + 'static,
{
    Arc::new(function)
}
