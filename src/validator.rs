use regex::Regex;
use std::sync::OnceLock;

/// Validates Cypher queries for common syntax errors and security issues
pub struct CypherValidator;

static PATTERNS: OnceLock<ValidationPatterns> = OnceLock::new();

struct ValidationPatterns {
    /// Pattern to detect basic Cypher syntax
    basic_cypher: Regex,
    /// Pattern to detect dangerous operations - matches DROP and various DELETE patterns
    dangerous_ops: Regex,
    /// Pattern to check for balanced parentheses
    match_clause: Regex,
    /// Pattern to check return clause exists
    return_clause: Regex,
}

impl ValidationPatterns {
    fn get() -> &'static Self {
        PATTERNS.get_or_init(|| Self {
            basic_cypher: Regex::new(r"(?i)(MATCH|CREATE|MERGE|DELETE|SET|REMOVE|RETURN|WITH|UNWIND|CALL)").unwrap(),
            // Matches the DROP or DELETE keyword (DETACH DELETE included) as a whole word.
            // Applied to the query with string literals, quoted identifiers and comments
            // masked out, so data such as 'Drop off package' is not mistaken for a clause.
            dangerous_ops: Regex::new(r"(?i)\b(DROP|DELETE)\b").unwrap(),
            match_clause: Regex::new(r"(?i)MATCH\s+").unwrap(),
            return_clause: Regex::new(r"(?i)RETURN\s+").unwrap(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ValidationResult {
    pub is_valid: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl CypherValidator {
    /// Validates a Cypher query for syntax and safety
    ///
    /// # Arguments
    ///
    /// * `query` - The Cypher query to validate
    ///
    /// # Returns
    ///
    /// A `ValidationResult` containing validation status and any errors/warnings
    #[must_use]
    pub fn validate(query: &str) -> ValidationResult {
        let mut errors = Vec::new();
        let mut warnings = Vec::new();

        let query = query.trim();
        let patterns = ValidationPatterns::get();

        // Check if query is empty
        if query.is_empty() {
            errors.push("Query is empty".to_string());
            return ValidationResult {
                is_valid: false,
                errors,
                warnings,
            };
        }

        // Check if query contains basic Cypher keywords
        if !patterns.basic_cypher.is_match(query) {
            errors.push("Query does not contain valid Cypher keywords".to_string());
        }

        // Keyword and bracket checks only look at executable Cypher: string literals,
        // backtick-quoted names and comments may contain anything.
        let masked = Self::mask_literals_and_comments(query);

        // Masking an unclosed string or comment would hide everything after it, including
        // unbalanced brackets, so an unclosed one is an error in itself.
        if let Some(what) = Self::unterminated_literal_or_comment(query) {
            errors.push(format!("Unterminated {what} in query"));
        }

        // Check for dangerous operations
        if Self::contains_dangerous_clause(&patterns.dangerous_ops, &masked) {
            errors.push("Query contains potentially dangerous operations (DROP, DELETE ALL)".to_string());
        }

        // Check for MATCH clause (most queries should have one)
        // Allow queries that start with other valid statements that don't require MATCH
        let query_upper = query.to_uppercase();
        let starts_with_non_match = query_upper.starts_with("CREATE")
            || query_upper.starts_with("MERGE")
            || query_upper.starts_with("CALL")
            || query_upper.starts_with("UNWIND");

        if !patterns.match_clause.is_match(query) && !starts_with_non_match {
            warnings.push("Query does not contain a MATCH clause".to_string());
        }

        // Check for RETURN clause
        if !patterns.return_clause.is_match(query) {
            warnings.push("Query does not contain a RETURN clause".to_string());
        }

        // Check for balanced parentheses
        if !Self::check_balanced_parentheses(&masked) {
            errors.push("Unbalanced parentheses in query".to_string());
        }

        // Check for balanced brackets
        if !Self::check_balanced_brackets(&masked) {
            errors.push("Unbalanced brackets in query".to_string());
        }

        ValidationResult {
            is_valid: errors.is_empty(),
            errors,
            warnings,
        }
    }

    /// Returns whether `masked` contains DROP or DELETE used as a clause keyword.
    ///
    /// The same words are legal symbolic names, so a match is skipped when it is a property
    /// name (`n.delete`, `{.drop}`), a label or relationship type (`:Drop`), a relationship-type
    /// alternative (`[:KEEP|DELETE]`), a parameter (`$delete`) or a map key (`{drop: 1}`).
    fn contains_dangerous_clause(
        dangerous_ops: &Regex,
        masked: &str,
    ) -> bool {
        dangerous_ops.find_iter(masked).any(|m| {
            let preceding = &masked[..m.start()];
            let after = masked[m.end()..].trim_start().chars().next();
            !(after == Some(':') || Self::is_symbolic_name_prefix(preceding))
        })
    }

    /// Returns whether the text before a DROP/DELETE match makes the match a symbolic name
    /// rather than a clause keyword.
    fn is_symbolic_name_prefix(preceding: &str) -> bool {
        // A parameter: `$` directly before the name, and not itself the end of an identifier
        // such as `n.flag$`, which would make the keyword a separate clause.
        if let Some(before_dollar) = preceding.strip_suffix('$') {
            return !before_dollar.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$');
        }
        let trimmed = preceding.trim_end();
        match trimmed.chars().next_back() {
            Some('.' | ':') => true,
            Some('|') => Self::is_relationship_type_list(&trimmed[..trimmed.len() - 1]),
            _ => false,
        }
    }

    /// Returns whether `text` ends with the start of a relationship-type list, such as
    /// `[:KEEP` or `[r:A|:B`, so that a following `|` separates relationship-type alternatives.
    /// A `|` elsewhere, as in `FOREACH (n IN ns | DELETE n)`, is not an exemption.
    fn is_relationship_type_list(mut text: &str) -> bool {
        loop {
            // A type name: an identifier, or a masked backtick-quoted name
            text = text.trim_end();
            text = if let Some(quoted) = text.strip_suffix('`') {
                match quoted.rfind('`') {
                    Some(open) => &quoted[..open],
                    None => return false,
                }
            } else {
                let name_start = text.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_').len();
                if name_start == text.len() {
                    return false;
                }
                &text[..name_start]
            };
            text = text.trim_end();
            let had_colon = text.ends_with(':');
            if had_colon {
                text = text[..text.len() - 1].trim_end();
            }
            if let Some(rest) = text.strip_suffix('|') {
                text = rest;
                continue;
            }
            if !had_colon {
                return false;
            }
            // The first type follows `[` or `[variable`
            let without_variable = text.trim_end_matches(|c: char| c.is_alphanumeric() || c == '_');
            return without_variable.trim_end().ends_with('[');
        }
    }

    /// Returns `query` with the contents of string literals, backtick-quoted identifiers and
    /// comments replaced by spaces, so keyword checks only see executable Cypher.
    fn mask_literals_and_comments(query: &str) -> String {
        let mut out = String::with_capacity(query.len());
        let mut chars = query.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\'' | '"' | '`' => {
                    out.push(c);
                    while let Some(inner) = chars.next() {
                        if inner == '\\' && c != '`' {
                            chars.next();
                            out.push_str("  ");
                        } else if inner == c {
                            out.push(c);
                            break;
                        } else {
                            out.push(' ');
                        }
                    }
                }
                '/' if chars.peek() == Some(&'/') => {
                    // A line comment ends at the line break, whether it is \n, \r\n or a lone \r.
                    for inner in chars.by_ref() {
                        if matches!(inner, '\n' | '\r') {
                            out.push(inner);
                            break;
                        }
                    }
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    let mut prev = ' ';
                    for inner in chars.by_ref() {
                        if prev == '*' && inner == '/' {
                            break;
                        }
                        prev = inner;
                    }
                    out.push(' ');
                }
                _ => out.push(c),
            }
        }
        out
    }

    /// Returns what is left open at the end of `query` (a string literal, a backtick-quoted
    /// name or a block comment), scanning with the same rules as `mask_literals_and_comments`.
    fn unterminated_literal_or_comment(query: &str) -> Option<&'static str> {
        let mut chars = query.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\'' | '"' | '`' => {
                    let mut closed = false;
                    while let Some(inner) = chars.next() {
                        if inner == '\\' && c != '`' {
                            chars.next();
                        } else if inner == c {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        return Some(if c == '`' {
                            "backtick-quoted name"
                        } else {
                            "string literal"
                        });
                    }
                }
                '/' if chars.peek() == Some(&'/') => {
                    for inner in chars.by_ref() {
                        if matches!(inner, '\n' | '\r') {
                            break;
                        }
                    }
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    let mut prev = ' ';
                    let mut closed = false;
                    for inner in chars.by_ref() {
                        if prev == '*' && inner == '/' {
                            closed = true;
                            break;
                        }
                        prev = inner;
                    }
                    if !closed {
                        return Some("block comment");
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Checks if parentheses are balanced in the query
    fn check_balanced_parentheses(query: &str) -> bool {
        let mut count = 0;
        for c in query.chars() {
            match c {
                '(' => count += 1,
                ')' => {
                    count -= 1;
                    if count < 0 {
                        return false;
                    }
                }
                _ => {}
            }
        }
        count == 0
    }

    /// Checks if brackets are balanced in the query
    fn check_balanced_brackets(query: &str) -> bool {
        let mut count = 0;
        for c in query.chars() {
            match c {
                '[' => count += 1,
                ']' => {
                    count -= 1;
                    if count < 0 {
                        return false;
                    }
                }
                _ => {}
            }
        }
        count == 0
    }

    /// Suggests fixes for common query errors
    ///
    /// # Arguments
    ///
    /// * `query` - The query to analyze
    /// * `error` - The error message from query execution
    ///
    /// # Returns
    ///
    /// A suggested fixed query, if applicable
    ///
    /// # Note
    ///
    /// This function is available for future use in direct query fixing.
    /// Currently, self-healing uses LLM-based regeneration which is more flexible.
    #[allow(dead_code)]
    pub fn suggest_fix(
        query: &str,
        error: &str,
    ) -> Option<String> {
        let query = query.trim();
        let error_lower = error.to_lowercase();

        // Common error patterns and fixes
        if error_lower.contains("syntax error") || error_lower.contains("invalid syntax") {
            // Try to fix common syntax issues

            // Missing RETURN clause
            if !query.to_uppercase().contains("RETURN") {
                return Some(format!("{query}\nRETURN *"));
            }
        }

        // Missing WHERE keyword before condition
        if (error_lower.contains("syntax error") || error_lower.contains("invalid syntax"))
            && query.contains('=')
            && !query.to_uppercase().contains("WHERE")
            && query.to_uppercase().contains("MATCH")
            && let Some(fixed) = Self::try_add_where_clause(query)
        {
            return Some(fixed);
        }

        // Property not found - suggest using toLower() or different property
        if error_lower.contains("property") && error_lower.contains("not found") {
            tracing::info!(
                "Property not found error, consider checking schema or using toLower() for case-insensitive matching"
            );
        }

        None
    }

    /// Attempts to add WHERE clause to a query that might need it
    fn try_add_where_clause(query: &str) -> Option<String> {
        // Look for pattern like: MATCH (n:Label) n.prop = value
        let re = Regex::new(r"(?i)(MATCH\s+\([^)]+\))\s+([a-zA-Z_][a-zA-Z0-9_]*\.[a-zA-Z_][a-zA-Z0-9_]*\s*=)").ok()?;

        if let Some(caps) = re.captures(query) {
            let _match_part = caps.get(1)?.as_str();
            let condition_start = caps.get(2)?.start();

            let before = &query[..condition_start];
            let after = &query[condition_start..];

            return Some(format!("{before}\nWHERE {after}"));
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_query() {
        let query = "MATCH (n:Person) WHERE n.name = 'John' RETURN n";
        let result = CypherValidator::validate(query);
        assert!(result.is_valid, "Query should be valid");
        assert!(result.errors.is_empty(), "Should have no errors");
    }

    #[test]
    fn test_empty_query() {
        let query = "";
        let result = CypherValidator::validate(query);
        assert!(!result.is_valid, "Empty query should be invalid");
        assert!(!result.errors.is_empty(), "Should have errors");
    }

    #[test]
    fn test_unbalanced_parentheses() {
        let query = "MATCH (n:Person WHERE n.name = 'John' RETURN n";
        let result = CypherValidator::validate(query);
        assert!(!result.is_valid, "Query with unbalanced parentheses should be invalid");
    }

    #[test]
    fn test_dangerous_operations() {
        let query = "MATCH (n) DROP n";
        let result = CypherValidator::validate(query);
        assert!(!result.is_valid, "Query with DROP should be invalid");
    }

    #[test]
    fn test_dangerous_keywords_inside_literals_are_ignored() {
        let queries = [
            "MATCH (t:Task) WHERE t.name = 'Drop off package' RETURN t",
            r#"MATCH (t:Task) WHERE t.note = "delete me later" RETURN t"#,
            "MATCH (t:Task) WHERE t.name = 'it\\'s a drop zone' RETURN t",
            "MATCH (n:`Drop Zone`) RETURN n",
            "MATCH (n) // drop this later\nRETURN n",
            "MATCH (n) /* delete */ RETURN n",
            "MATCH (b:Backdrop) RETURN b.deleted_at",
            "MATCH (n) RETURN n.delete, n.drop",
            "MATCH (n) RETURN n . DELETE",
            "MATCH (n) RETURN n {.drop, .delete}",
            "MATCH (n:Drop)-[:DELETE]->(m) RETURN n, m",
            "MATCH (n) WHERE n.name = $drop RETURN n",
            "MATCH (n) RETURN {drop: n.name, delete : 1}",
            "MATCH (n)-[:LIKES|DELETE]->(m) RETURN n, m",
            "MATCH (n)-[:KEEP|:DROP]->(m) RETURN n, m",
            "MATCH (n)-[r:A | `B c` | DELETE*1..2]->(m) RETURN r",
        ];
        for query in queries {
            let result = CypherValidator::validate(query);
            assert!(result.is_valid, "{query} should be valid: {:?}", result.errors);
        }
    }

    #[test]
    fn test_dangerous_keywords_are_still_detected() {
        let queries = [
            "MATCH (n) DELETE n",
            "MATCH (n) DETACH DELETE n",
            "MATCH (n {name: 'x'}) DELETE n",
            "DROP INDEX ON :Person(name)",
            "MATCH (n) WHERE n.name = 'a' DELETE n",
            "MATCH (n) WITH n.delete AS d, n DELETE n",
            "MATCH (n:Drop) DELETE n",
            "MATCH (n) WHERE n.flag$ DELETE n",
            "MATCH p = (n)-[:A]->() FOREACH (x IN nodes(p) | DELETE x)",
            "MATCH (n) WITH collect(n) AS ns FOREACH (x IN ns | DELETE x)",
            "MATCH (n)-[:A]->(m) WITH [x IN [n, m] WHERE x:Foo | x] AS xs FOREACH (x IN xs | DELETE x)",
        ];
        for query in queries {
            let result = CypherValidator::validate(query);
            assert!(!result.is_valid, "{query} should be flagged");
        }
    }

    #[test]
    fn test_balanced_parentheses() {
        assert!(CypherValidator::check_balanced_parentheses("()"));
        assert!(CypherValidator::check_balanced_parentheses("(())"));
        assert!(CypherValidator::check_balanced_parentheses("(()())"));
        assert!(!CypherValidator::check_balanced_parentheses("(()"));
        assert!(!CypherValidator::check_balanced_parentheses("())"));
    }

    // -- Brackets inside strings, names and comments don't count (#8)

    #[test]
    fn brackets_inside_string_literals_are_ignored() {
        for query in [
            "MATCH (n:Post) WHERE n.text CONTAINS ':)' RETURN n",
            "MATCH (n:Post) WHERE n.name = '[draft' RETURN n",
            "MATCH (n:Post) WHERE n.name = \"(a\" RETURN n",
            "MATCH (n) RETURN n.x AS `a(` ",
            "MATCH (n) // see (note\nRETURN n",
            "MATCH (n) /* [ */ RETURN n",
        ] {
            let result = CypherValidator::validate(query);
            assert!(result.is_valid, "{query}: {:?}", result.errors);
        }
    }

    #[test]
    fn real_unbalanced_brackets_are_still_rejected() {
        let result = CypherValidator::validate("MATCH (n WHERE n.text = ')' RETURN n");
        assert!(
            result.errors.iter().any(|e| e.contains("parentheses")),
            "{:?}",
            result.errors
        );
        let result = CypherValidator::validate("MATCH (n) RETURN [1, 2");
        assert!(
            result.errors.iter().any(|e| e.contains("brackets")),
            "{:?}",
            result.errors
        );
    }

    // -- Unclosed strings and comments are errors, not hidden text

    #[test]
    fn unterminated_literals_and_comments_are_errors() {
        for (query, what) in [
            ("MATCH (n WHERE n.x = 'abc RETURN n", "string literal"),
            ("MATCH (n) WHERE n.x = \"abc RETURN n", "string literal"),
            ("MATCH (n) RETURN n.x AS `abc", "backtick-quoted name"),
            ("MATCH (n) /* note RETURN n", "block comment"),
        ] {
            let result = CypherValidator::validate(query);
            assert!(!result.is_valid, "{query}");
            assert!(
                result.errors.iter().any(|e| e == &format!("Unterminated {what} in query")),
                "{query}: {:?}",
                result.errors
            );
        }
    }

    #[test]
    fn closed_literals_with_escapes_are_not_unterminated() {
        for query in [
            r"MATCH (n) WHERE n.x = 'it\'s' RETURN n",
            "MATCH (n) WHERE n.x = \"a \\\" b\" RETURN n",
            "MATCH (n) // trailing comment",
        ] {
            assert_eq!(CypherValidator::unterminated_literal_or_comment(query), None, "{query}");
        }
    }

    #[test]
    fn a_line_comment_ends_at_a_lone_carriage_return() {
        // The `)` after the comment is code: the query has one parenthesis too many.
        let result = CypherValidator::validate("MATCH (n) // note\rRETURN n)");
        assert!(!result.is_valid, "the bracket after the comment must be checked");
        let result = CypherValidator::validate("MATCH (n) // note\rRETURN n");
        assert!(result.is_valid, "{:?}", result.errors);
    }
}
