//! A parser/builder for PocketBase `CREATE INDEX` expressions.
//!
//! Collection JSON stores indexes as raw `CREATE INDEX` SQL strings. The
//! physical table sync must inspect them to learn the index name, uniqueness
//! and columns (for unique-field detection), and must be able to rewrite the
//! table name when a collection is renamed.

/// A single parsed index column.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexColumn {
    /// Column name or raw SQL expression.
    pub name: String,
    /// Optional `COLLATE` value.
    pub collate: String,
    /// Optional `ASC`/`DESC` sort direction.
    pub sort: String,
}

/// A parsed `CREATE INDEX` expression.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexExpr {
    /// Optional schema prefix.
    pub schema_name: String,
    /// Index name.
    pub index_name: String,
    /// Indexed table name.
    pub table_name: String,
    /// Optional `WHERE` predicate, verbatim.
    pub where_clause: String,
    /// Indexed columns/expressions.
    pub columns: Vec<IndexColumn>,
    /// Whether the index is `UNIQUE`.
    pub unique: bool,
    /// Whether the expression contains `IF NOT EXISTS`.
    pub optional: bool,
}

impl IndexExpr {
    /// Parses a `CREATE INDEX` expression.
    ///
    /// Incomplete or malformed input yields an expression for which
    /// [`IndexExpr::is_valid`] returns `false` (matching PocketBase's
    /// `dbutils.ParseIndex`).
    pub fn parse(raw: &str) -> Self {
        // Keep trailing whitespace: Go's `indexRegex` treats
        // `... WHERE<space>` as a partial index with an empty predicate and
        // normalizes it away when rebuilding the expression.
        let source = raw.trim_start();
        let bytes = source.as_bytes();
        let mut cursor = 0usize;

        if !read_keyword(bytes, &mut cursor, "create") {
            return Self::default();
        }

        let mut result = Self {
            unique: read_keyword(bytes, &mut cursor, "unique"),
            ..Self::default()
        };

        if !read_keyword(bytes, &mut cursor, "index") {
            return Self::default();
        }

        if read_keyword(bytes, &mut cursor, "if") {
            if !read_keyword(bytes, &mut cursor, "not")
                || !read_keyword(bytes, &mut cursor, "exists")
            {
                return Self::default();
            }
            result.optional = true;
        }

        skip_ws(bytes, &mut cursor);
        let name_start = cursor;
        while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() && bytes[cursor] != b'('
        {
            cursor += 1;
        }
        let raw_name = &source[name_start..cursor];
        if raw_name.is_empty() {
            return Self::default();
        }

        let mut parts = split_unquoted(raw_name, '.');
        match parts.len() {
            1 => result.index_name = unquote(parts.remove(0).trim()),
            2 => {
                result.schema_name = unquote(parts.remove(0).trim());
                result.index_name = unquote(parts.remove(0).trim());
            }
            _ => return Self::default(),
        }

        if !read_keyword(bytes, &mut cursor, "on") {
            return Self::default();
        }

        skip_ws(bytes, &mut cursor);
        let table_start = cursor;
        while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() && bytes[cursor] != b'('
        {
            cursor += 1;
        }
        // Go's `ParseIndex` ignores the table name (it always resets it to a
        // placeholder before validating), so an empty/wrong table name still
        // yields a valid expression.
        result.table_name = unquote(&source[table_start..cursor]);

        skip_ws(bytes, &mut cursor);
        if cursor >= bytes.len() || bytes[cursor] != b'(' {
            return Self::default();
        }
        cursor += 1;

        let columns_start = cursor;
        let mut depth = 1usize;
        let mut quote: Option<u8> = None;
        while cursor < bytes.len() {
            let ch = bytes[cursor];
            match quote {
                Some(q) => {
                    if ch == q {
                        quote = None;
                    }
                }
                None => match ch {
                    b'\'' | b'"' | b'`' => quote = Some(ch),
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                },
            }
            cursor += 1;
        }

        if depth != 0 {
            return Self::default();
        }

        let columns_raw = &source[columns_start..cursor];
        cursor += 1; // closing ')'

        let mut columns = Vec::new();
        for raw_column in split_top_level(columns_raw, ',') {
            match parse_column(&raw_column) {
                Some(column) => columns.push(column),
                None => return Self::default(),
            }
        }
        if columns.is_empty() {
            return Self::default();
        }
        result.columns = columns;

        skip_ws(bytes, &mut cursor);
        if cursor >= bytes.len() {
            return result;
        }
        // Go's `indexRegex` is anchored with `\s*$` and only accepts a
        // trailing ` WHERE <expr>`; any other trailing token makes the whole
        // expression invalid instead of being silently ignored.
        if !read_keyword(bytes, &mut cursor, "where") {
            return Self::default();
        }
        // The regex requires at least one whitespace character after WHERE
        // (`\s+where\s+`), so a bare trailing `WHERE` is invalid.
        if cursor >= bytes.len() || !bytes[cursor].is_ascii_whitespace() {
            return Self::default();
        }
        result.where_clause = source[cursor..].trim().to_owned();

        result
    }

    /// Returns `true` when the expression has enough parts to build valid SQL.
    pub fn is_valid(&self) -> bool {
        !self.index_name.is_empty() && !self.columns.is_empty()
    }

    /// Builds the `CREATE INDEX` SQL expression.
    ///
    /// Returns an empty string when [`IndexExpr::is_valid`] is `false`.
    pub fn build(&self) -> String {
        if !self.is_valid() {
            return String::new();
        }

        let mut out = String::from("CREATE ");
        if self.unique {
            out.push_str("UNIQUE ");
        }
        out.push_str("INDEX ");
        if self.optional {
            out.push_str("IF NOT EXISTS ");
        }
        if !self.schema_name.is_empty() {
            out.push('`');
            out.push_str(&escape_identifier(&self.schema_name));
            out.push_str("`.");
        }
        out.push('`');
        out.push_str(&escape_identifier(&self.index_name));
        out.push_str("` ON `");
        out.push_str(&escape_identifier(&self.table_name));
        out.push_str("` (");

        if self.columns.len() > 1 {
            out.push('\n');
            out.push_str("  ");
        }

        let mut has_column = false;
        for column in &self.columns {
            let name = column.name.trim();
            if name.is_empty() {
                continue;
            }
            if has_column {
                out.push_str(",\n  ");
            }

            if name.contains('(') || name.contains(' ') {
                out.push_str(name);
            } else {
                out.push('`');
                out.push_str(&escape_identifier(name));
                out.push('`');
            }

            if !column.collate.is_empty() {
                out.push_str(" COLLATE ");
                out.push_str(&column.collate);
            }
            if !column.sort.is_empty() {
                out.push(' ');
                out.push_str(&column.sort.to_uppercase());
            }
            has_column = true;
        }

        if has_column && self.columns.len() > 1 {
            out.push('\n');
        }

        out.push(')');

        if !self.where_clause.is_empty() {
            out.push_str(" WHERE ");
            out.push_str(&self.where_clause);
        }

        out
    }

    /// Returns a copy normalized to index the given table name.
    pub fn normalized_for(&self, table_name: &str) -> Self {
        let mut result = self.clone();
        result.table_name = table_name.to_owned();
        result
    }
}

/// Finds the first single-column unique index for `column`.
///
/// This mirrors PocketBase's `dbutils.FindSingleColumnUniqueIndex` (the `WHERE`
/// predicate is ignored).
pub fn find_single_column_unique_index<'a, I>(indexes: I, column: &str) -> Option<IndexExpr>
where
    I: IntoIterator<Item = &'a String>,
{
    for raw in indexes {
        let parsed = IndexExpr::parse(raw);
        if parsed.unique
            && parsed.columns.len() == 1
            && parsed.columns[0].name.eq_ignore_ascii_case(column)
        {
            return Some(parsed);
        }
    }
    None
}

fn parse_column(raw: &str) -> Option<IndexColumn> {
    let mut name = raw.trim().to_owned();
    if name.is_empty() {
        return None;
    }

    let mut sort = String::new();
    if let Some((rest, last)) = split_last_word(&name)
        && (last.eq_ignore_ascii_case("asc") || last.eq_ignore_ascii_case("desc"))
    {
        sort = last.to_uppercase();
        name = rest.trim_end().to_owned();
    }

    let mut collate = String::new();
    if let Some((rest, last)) = split_last_word(&name) {
        if last.eq_ignore_ascii_case("collate") {
            return None;
        }
        let (before_collate, keyword) = split_last_word(rest)?;
        if keyword.eq_ignore_ascii_case("collate") {
            collate = unquote(last.trim());
            name = before_collate.trim_end().to_owned();
        }
    }

    let name = unquote(name.trim());
    if name.is_empty() {
        return None;
    }

    Some(IndexColumn {
        name,
        collate,
        sort,
    })
}

fn split_last_word(value: &str) -> Option<(&str, &str)> {
    let trimmed = value.trim_end();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut in_whitespace = false;
    let mut whitespace_start = 0usize;
    let mut last_boundary: Option<(usize, usize)> = None;

    for (index, ch) in trimmed.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            in_whitespace = false;
            continue;
        }

        match ch {
            '\'' | '"' | '`' => {
                quote = Some(ch);
                if in_whitespace {
                    last_boundary = Some((whitespace_start, index));
                    in_whitespace = false;
                }
            }
            '(' => {
                depth += 1;
                in_whitespace = false;
            }
            ')' => {
                depth -= 1;
                in_whitespace = false;
            }
            c if c.is_whitespace() && depth == 0 => {
                if !in_whitespace {
                    whitespace_start = index;
                    in_whitespace = true;
                }
            }
            _ => {
                if in_whitespace {
                    last_boundary = Some((whitespace_start, index));
                    in_whitespace = false;
                }
            }
        }
    }

    let (boundary, word_start) = last_boundary?;
    Some((&trimmed[..boundary], &trimmed[word_start..]))
}

fn split_top_level(value: &str, separator: char) -> Vec<String> {
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<char> = None;

    for (index, ch) in value.char_indices() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' | '`' => quote = Some(ch),
                '(' => depth += 1,
                ')' => depth -= 1,
                c if c == separator && depth == 0 => {
                    result.push(value[start..index].to_owned());
                    start = index + ch.len_utf8();
                }
                _ => {}
            },
        }
    }
    result.push(value[start..].to_owned());
    result
}

fn split_unquoted(value: &str, separator: char) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    for (index, ch) in value.char_indices() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                }
            }
            None => {
                if matches!(ch, '\'' | '"' | '`' | '[') {
                    quote = Some(if ch == '[' { ']' } else { ch });
                } else if ch == separator {
                    result.push(&value[start..index]);
                    start = index + ch.len_utf8();
                }
            }
        }
    }
    result.push(&value[start..]);
    result
}

fn unquote(value: &str) -> String {
    value
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '[' | ']'))
        .to_owned()
}

fn escape_identifier(value: &str) -> String {
    value.replace('`', "``")
}

fn skip_ws(bytes: &[u8], cursor: &mut usize) {
    while *cursor < bytes.len() && bytes[*cursor].is_ascii_whitespace() {
        *cursor += 1;
    }
}

fn read_keyword(bytes: &[u8], cursor: &mut usize, keyword: &str) -> bool {
    skip_ws(bytes, cursor);
    let keyword = keyword.as_bytes();
    if bytes.len() < *cursor + keyword.len() {
        return false;
    }
    if !bytes[*cursor..*cursor + keyword.len()].eq_ignore_ascii_case(keyword) {
        return false;
    }
    let end = *cursor + keyword.len();
    if bytes
        .get(end)
        .is_some_and(|b| !b.is_ascii_whitespace() && *b != b'(')
    {
        return false;
    }
    *cursor = end;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unique_partial_index() {
        let parsed = IndexExpr::parse(
            "CREATE UNIQUE INDEX `__pb_users_auth__email_idx` ON `users` (`email`) WHERE `email` != ''",
        );
        assert!(parsed.unique);
        assert!(!parsed.optional);
        assert_eq!(parsed.index_name, "__pb_users_auth__email_idx");
        assert_eq!(parsed.table_name, "users");
        assert_eq!(parsed.columns.len(), 1);
        assert_eq!(parsed.columns[0].name, "email");
        assert_eq!(parsed.where_clause, "`email` != ''");
    }

    #[test]
    fn parses_multi_column_index_and_rebuilds_it() {
        let raw =
            "CREATE INDEX idx_mfas_collectionRef_recordRef ON _mfas (collectionRef,recordRef)";
        let parsed = IndexExpr::parse(raw);
        assert!(parsed.is_valid());
        assert_eq!(parsed.columns.len(), 2);
        let rebuilt = parsed.build();
        assert!(rebuilt.contains("ON `_mfas`"));
        assert!(rebuilt.contains("`collectionRef`"));
        assert!(rebuilt.contains("`recordRef`"));
    }

    #[test]
    fn parses_expressions_and_sorts() {
        let parsed = IndexExpr::parse(
            "CREATE UNIQUE INDEX `idx` ON `t` (lower(`email`) COLLATE NOCASE DESC, `a` ASC) WHERE a > 1",
        );
        assert_eq!(parsed.columns.len(), 2);
        assert_eq!(parsed.columns[0].name, "lower(`email`)");
        assert_eq!(parsed.columns[0].collate, "NOCASE");
        assert_eq!(parsed.columns[0].sort, "DESC");
        assert_eq!(parsed.columns[1].sort, "ASC");
    }

    #[test]
    fn invalid_expressions_are_not_valid() {
        for raw in [
            "",
            "not an index",
            "create index '' on '' ()",
            "create index idx on t (",
        ] {
            assert!(!IndexExpr::parse(raw).is_valid(), "expected invalid: {raw}");
        }
    }

    #[test]
    fn finds_single_column_unique_index() {
        let indexes = vec![
            "CREATE INDEX `idx_name` ON `t` (`name`)".to_owned(),
            "CREATE UNIQUE INDEX `idx_email` ON `t` (`email`) WHERE email != ''".to_owned(),
        ];
        assert!(find_single_column_unique_index(&indexes, "email").is_some());
        assert!(find_single_column_unique_index(&indexes, "name").is_none());
    }
}
