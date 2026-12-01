//! Small glob matcher used by [`crate::TemplateRegistry::load_fs`].
//!
//! Supports `*` (any characters except `/`), `**` (any characters including
//! `/`), and `?` (one character except `/`). Patterns are matched against
//! paths relative to the load root.

/// Returns whether `path` matches `pattern`.
pub(crate) fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern = normalize(pattern);
    let path = normalize(path);
    let pattern: Vec<char> = pattern.chars().collect();
    let path: Vec<char> = path.chars().collect();
    match_from(&pattern, 0, &path, 0)
}

fn normalize(value: &str) -> String {
    value
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_owned()
}

fn match_from(
    pattern: &[char],
    mut pattern_index: usize,
    path: &[char],
    mut path_index: usize,
) -> bool {
    while pattern_index < pattern.len() {
        match pattern[pattern_index] {
            '*' => {
                if pattern.get(pattern_index + 1) == Some(&'*') {
                    let mut next = pattern_index + 2;
                    if pattern.get(next) == Some(&'/') {
                        // `**/` matches zero or more directories.
                        if match_from(pattern, next + 1, path, path_index) {
                            return true;
                        }
                        let mut cursor = path_index;
                        while cursor < path.len() {
                            if path[cursor] == '/'
                                && match_from(pattern, next + 1, path, cursor + 1)
                            {
                                return true;
                            }
                            cursor += 1;
                        }
                        return false;
                    }
                    while next < pattern.len() && pattern[next] == '*' {
                        next += 1;
                    }
                    let mut cursor = path_index;
                    loop {
                        if match_from(pattern, next, path, cursor) {
                            return true;
                        }
                        if cursor >= path.len() {
                            return false;
                        }
                        cursor += 1;
                    }
                }
                let mut cursor = path_index;
                loop {
                    if match_from(pattern, pattern_index + 1, path, cursor) {
                        return true;
                    }
                    if cursor >= path.len() || path[cursor] == '/' {
                        return false;
                    }
                    cursor += 1;
                }
            }
            '?' => {
                if path_index >= path.len() || path[path_index] == '/' {
                    return false;
                }
                pattern_index += 1;
                path_index += 1;
            }
            literal => {
                if path_index >= path.len() || path[path_index] != literal {
                    return false;
                }
                pattern_index += 1;
                path_index += 1;
            }
        }
    }
    path_index == path.len()
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    #[test]
    fn matches_simple_patterns() {
        assert!(glob_match("*.html", "a.html"));
        assert!(!glob_match("*.html", "dir/a.html"));
        assert!(glob_match("?.html", "a.html"));
        assert!(!glob_match("?.html", "ab.html"));
    }

    #[test]
    fn matches_recursive_patterns() {
        assert!(glob_match("**/*.html", "a.html"));
        assert!(glob_match("**/*.html", "dir/a.html"));
        assert!(glob_match("**/*.html", "dir/sub/a.html"));
        assert!(glob_match("emails/**/*.html", "emails/a.html"));
        assert!(glob_match("emails/**/*.html", "emails/dir/a.html"));
        assert!(!glob_match("emails/**/*.html", "other/dir/a.html"));
    }

    #[test]
    fn matches_exact_paths() {
        assert!(glob_match("emails/welcome.html", "emails/welcome.html"));
        assert!(!glob_match("emails/welcome.html", "emails/other.html"));
    }
}
