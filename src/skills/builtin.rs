//! Compile-time-embedded, curated read-only `FalkorDB` Cypher skills.
//!
//! These ship inside the crate so every consumer — library, napi bindings, browser, and server — gets
//! `FalkorDB`-specific Cypher context by default, not only the Docker image (which loads skills from
//! `SKILLS_DIR`). See `assets/cypher-skills/SOURCE.md` for provenance and curation rules.

use super::parser::{Skill, parse_skill};
use std::collections::HashMap;

/// Curated, read-only `FalkorDB` Cypher skills embedded at compile time.
///
/// Each entry is `(stable_id, raw skill.md)`. The set is deliberately read-only (issue #82 option A):
/// no DDL/write or operational/admin skills are bundled.
const BUILTIN_SKILLS: &[(&str, &str)] = &[
    (
        "falkordb-index-aware-predicates",
        include_str!("../../assets/cypher-skills/falkordb-index-aware-predicates/skill.md"),
    ),
    (
        "falkordb-fulltext-search",
        include_str!("../../assets/cypher-skills/falkordb-fulltext-search/skill.md"),
    ),
    (
        "falkordb-vector-search",
        include_str!("../../assets/cypher-skills/falkordb-vector-search/skill.md"),
    ),
    (
        "falkordb-parameterized-queries",
        include_str!("../../assets/cypher-skills/falkordb-parameterized-queries/skill.md"),
    ),
    (
        "falkordb-path-finding",
        include_str!("../../assets/cypher-skills/falkordb-path-finding/skill.md"),
    ),
];

/// Stable IDs of upstream `FalkorDB/skills` cypher-skills that perform writes/DDL. Under
/// [`SkillProfile::ReadOnly`] these are filtered out of any externally supplied catalog so the
/// read-only contract holds for the server's `SKILLS_DIR` override too, not just the built-in set.
const WRITE_SKILL_IDS: &[&str] = &[
    "create-range-indexes",
    "create-and-query-fulltext-indexes",
    "create-and-query-vector-indexes",
    "manage-constraints",
    "create-nodes-and-relationships",
    "update-and-remove-properties",
    "use-merge-to-avoid-duplicates",
];

/// Which skills are eligible for inclusion in the prompt.
///
/// Today text-to-cypher only generates read-only queries, so [`SkillProfile::ReadOnly`] is the only
/// profile. A future write/DDL generation mode would add its own variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillProfile {
    /// Only read-only skills. Known write/DDL skills are filtered out.
    #[default]
    ReadOnly,
}

/// Returns true if `id` names a known write/DDL skill that must be excluded under a read-only profile.
#[must_use]
pub(super) fn is_write_skill(id: &str) -> bool {
    WRITE_SKILL_IDS.contains(&id)
}

/// Returns true if any code block in `content` contains a Cypher write/DDL clause.
///
/// Code blocks are the Markdown ones: fenced with ```` ``` ```` or `~~~` (three or more), and indented
/// by four spaces or a tab. Text between a pair of ```` ``` ```` anywhere on a line also counts, so a
/// fence written after other text (`Example: ```cypher`) is still read. Only code is scanned (not
/// prose), so a read-only skill whose notes merely *mention* write clauses (e.g. "writes such as
/// CREATE are rejected") is not misclassified. This complements the [`is_write_skill`] ID denylist
/// with a best-effort content check for arbitrary external skills; the hard read-only boundary
/// remains `GRAPH.RO_QUERY` at execution time. When unsure it flags the skill: a read-only skill
/// left out costs less than a write skill kept.
#[must_use]
pub(super) fn teaches_write_cypher(content: &str) -> bool {
    backtick_pairs_teach_write_cypher(content) || markdown_code_teaches_write_cypher(content)
}

const WRITE_CLAUSES: &[&str] = &["CREATE", "MERGE", "DELETE", "SET", "REMOVE", "DROP"];

fn has_write_clause(code: &str) -> bool {
    let normalized = code.to_uppercase().replace(|c: char| !c.is_ascii_alphanumeric(), " ");
    normalized.split_whitespace().any(|word| WRITE_CLAUSES.contains(&word))
}

/// The text between each pair of ```` ``` ````, wherever the pair is. Text after an unpaired
/// ```` ``` ```` is not counted: a stray one, such as a tab-indented ```` ``` ```` that is itself
/// indented code, would otherwise make the rest of the skill read as code.
fn backtick_pairs_teach_write_cypher(content: &str) -> bool {
    let segments: Vec<&str> = content.split("```").collect();
    let closed = segments.len().saturating_sub(1) / 2 * 2;
    segments[..=closed.min(segments.len() - 1)]
        .iter()
        .skip(1)
        .step_by(2)
        .any(|code| has_write_clause(code))
}

/// The fenced and indented code blocks, read line by line.
fn markdown_code_teaches_write_cypher(content: &str) -> bool {
    // The open fence's character, length, the indentation of the block it sits in (0 at top
    // level, the content column inside a list item) and how many block quotes it is in.
    // A fence closes on the same character, at least as long.
    let mut fence: Option<(char, usize, usize, usize)> = None;
    // Whether the previous line left a paragraph open. Indented code can't interrupt a paragraph
    // (an indented line there is a continuation of the text), but it may follow a blank line or
    // a heading.
    let mut paragraph_open = false;
    // The column where the content of the current list item (`- ...`, `1. ...`) starts, while
    // the text being read belongs to one: there a fence may be indented four or more columns,
    // and indented code starts four columns past the content, not at four.
    let mut list_content: Option<usize> = None;
    for line in content.lines() {
        // Code inside a block quote (`> ~~~`, `> > CREATE ...`) is read without its quote markers.
        // Inside a fence only the fence's own quote markers are removed: in a top-level fence,
        // `> ~~~` is a line of code, not a quoted closing fence.
        let open_quotes = fence.map_or(usize::MAX, |(_, _, _, quotes)| quotes);
        let (line, quotes) = strip_block_quote_markers(line, open_quotes);
        if fence.is_some() && quotes < open_quotes {
            // The block quote holding the fence has ended, and the fence with it.
            fence = None;
        }
        // Only spaces and tabs indent; other whitespace (a no-break space) is text.
        let trimmed = line.trim_start_matches([' ', '\t']);
        let indent = columns(&line[..line.len() - trimmed.len()], 0);

        if let Some((open_char, open_len, open_indent, _)) = fence {
            // A closer matches the opener and is indented less than four columns within the block
            // the fence sits in (at most three spaces at top level); deeper, it is code.
            let closes = fence_marker(trimmed).is_some_and(|(c, len, blank_after)| {
                c == open_char && len >= open_len && blank_after && indent < open_indent + 4
            });
            if closes {
                fence = None;
            } else if has_write_clause(line) {
                return true;
            }
            paragraph_open = false;
            continue;
        }

        // A list item's marker is not part of its content: `- ```cypher` opens a fence. A marker
        // indented as far as code would be (four columns, or four past the content of the item
        // it sits in) is not a marker: `    1. CREATE ...` is indented code (or paragraph text).
        // A rule written with spaces (`- - -`, `* * *`) is a rule, not an item.
        let code_column = list_content.map_or(4, |content| content + 4);
        let item = list_marker_len(trimmed)
            .filter(|_| indent < code_column && !is_thematic_break(trimmed))
            .map(|len| {
                let content = &trimmed[len..];
                let body = content.trim_start_matches([' ', '\t']);
                let marker_end = columns(&trimmed[..len], indent);
                (body, columns(&content[..content.len() - body.len()], marker_end))
            });
        let (body, body_indent) = item.unwrap_or((trimmed, indent));
        if trimmed.is_empty() {
            // A list item continues across blank lines; a paragraph doesn't.
            paragraph_open = false;
            continue;
        }
        if item.is_none()
            && list_content.is_some_and(|content| indent < content)
            && (!paragraph_open || fence_marker(trimmed).is_some() || interrupts_paragraph(trimmed))
        {
            // Text back at the margin ends the list item, unless it continues its paragraph. A
            // fence, a heading or a rule can't continue a paragraph, so they always end it.
            list_content = None;
        }

        // A fence opens when indented fewer than four columns, or deeper inside a list item, where
        // the indentation belongs to the item. Otherwise four columns make it indented code (or,
        // after a paragraph, a continuation of the text). A backtick opener's info string can't
        // contain backticks: ```example``` on one line is inline code, not a fence.
        let opener = fence_marker(body)
            .filter(|&(c, len, _)| (indent < 4 || list_content.is_some()) && (c != '`' || !body[len..].contains('`')));
        let code_column = list_content.map_or(4, |content| content + 4);
        if let Some((c, len, _)) = opener {
            let container = if item.is_some() {
                body_indent
            } else if indent < 4 {
                0
            } else {
                indent
            };
            fence = Some((c, len, container, quotes));
            paragraph_open = false;
        } else if item.is_none() && indent >= code_column {
            // Indented code, unless it continues the open paragraph (or list item).
            if !paragraph_open && has_write_clause(line) {
                return true;
            }
        } else {
            // Text: a heading, or a setext underline or rule (`===`, `---`), doesn't leave a
            // paragraph open, anything else does.
            paragraph_open =
                item.is_some() || !(is_atx_heading(trimmed) || is_underline(trimmed) || is_thematic_break(trimmed));
        }
        if item.is_some() {
            list_content = Some(body_indent);
        }
    }
    false
}

/// Columns taken by `whitespace` written from `start`; a tab advances to the next multiple of four.
fn columns(
    whitespace: &str,
    start: usize,
) -> usize {
    whitespace.chars().fold(
        start,
        |column, c| {
            if c == '\t' { column / 4 * 4 + 4 } else { column + 1 }
        },
    )
}

/// A run of three or more backticks or tildes at the start of `trimmed`: its character, its length, and whether only
/// spaces or tabs follow it, which a closing fence requires.
fn fence_marker(trimmed: &str) -> Option<(char, usize, bool)> {
    ['`', '~'].into_iter().find_map(|c| {
        let run = trimmed.chars().take_while(|&x| x == c).count();
        let blank_after = trimmed[run * c.len_utf8()..].trim_matches([' ', '\t']).is_empty();
        (run >= 3).then_some((c, run, blank_after))
    })
}

/// Whether a line (without its indentation) is a setext heading underline or a thematic break:
/// only `=`, or only `-` (spaces allowed between them).
fn is_underline(trimmed: &str) -> bool {
    let marks = trimmed.trim_end_matches([' ', '\t']);
    !marks.is_empty() && (marks.chars().all(|c| c == '=') || marks.chars().all(|c| c == '-' || c == ' '))
}

/// A line without its first `max` Markdown block-quote markers, and how many were removed. A
/// marker is a `>` indented less than four spaces, with the one optional space after it; nested
/// quotes (`> > text`) have one per level.
fn strip_block_quote_markers(
    line: &str,
    max: usize,
) -> (&str, usize) {
    let mut rest = line;
    let mut removed = 0;
    while removed < max {
        let indent = rest.len() - rest.trim_start_matches(' ').len();
        match rest[indent..].strip_prefix('>') {
            Some(after) if indent < 4 => rest = after.strip_prefix(' ').unwrap_or(after),
            _ => break,
        }
        removed += 1;
    }
    (rest, removed)
}

/// Whether a line (without its indentation) starts a block that ends an open paragraph instead of
/// continuing it: a heading, or a rule.
fn interrupts_paragraph(trimmed: &str) -> bool {
    is_atx_heading(trimmed) || is_thematic_break(trimmed)
}

/// Whether a line (without its indentation) is a thematic break: three or more `-`, `*` or `_`,
/// all the same, with only spaces or tabs between them (`---`, `- - -`, `* * *`).
fn is_thematic_break(trimmed: &str) -> bool {
    let Some(mark) = trimmed.chars().next().filter(|c| matches!(c, '-' | '*' | '_')) else {
        return false;
    };
    trimmed.chars().all(|c| c == mark || c == ' ' || c == '\t') && trimmed.matches(mark).count() >= 3
}

/// Whether a line (without its indentation) is a Markdown heading: one to six `#` followed by a
/// space, a tab or the end of the line (`#hashtag` and `#1 rule` are text).
fn is_atx_heading(trimmed: &str) -> bool {
    let hashes = trimmed.chars().take_while(|&c| c == '#').count();
    (1..=6).contains(&hashes) && trimmed[hashes..].chars().next().is_none_or(|c| c == ' ' || c == '\t')
}

/// The length of the list-item marker that starts a line (without its indentation): `-`, `*` or
/// `+`, or a number followed by `.` or `)`, then a space or a tab. `None` if the line isn't a list
/// item.
fn list_marker_len(trimmed: &str) -> Option<usize> {
    let marker = if trimmed.starts_with(['-', '*', '+']) {
        1
    } else {
        let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
        if !(1..=9).contains(&digits) || !trimmed[digits..].starts_with(['.', ')']) {
            return None;
        }
        digits + 1
    };
    trimmed[marker..].starts_with([' ', '\t']).then_some(marker)
}

/// Parse the embedded skills into a map keyed by stable ID.
///
/// Embedded assets are validated by tests (`builtin_skills_all_parse`), so a parse failure here means a
/// malformed vendored file slipped through; it is logged and skipped rather than panicking in a
/// library constructor.
pub(super) fn builtin_skills() -> HashMap<String, Skill> {
    let mut skills = HashMap::with_capacity(BUILTIN_SKILLS.len());
    for (id, raw) in BUILTIN_SKILLS {
        match parse_skill(id, raw) {
            Ok(skill) => {
                skills.insert((*id).to_string(), skill);
            }
            Err(e) => {
                tracing::error!("Built-in skill '{id}' failed to parse: {e}");
            }
        }
    }
    skills
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_skills_all_parse() {
        // Guards against vendoring a malformed skill.md: every embedded asset must parse.
        for (id, raw) in BUILTIN_SKILLS {
            let skill = parse_skill(id, raw).unwrap_or_else(|e| panic!("built-in skill '{id}' must parse: {e}"));
            assert_eq!(&skill.id, id);
            assert!(!skill.name.trim().is_empty(), "skill '{id}' has empty name");
            assert!(
                !skill.description.trim().is_empty(),
                "skill '{id}' has empty description"
            );
            assert!(!skill.content.trim().is_empty(), "skill '{id}' has empty body");
        }
    }

    #[test]
    fn builtin_skills_are_read_only() {
        // None of the bundled skills may be a known write/DDL skill, and none should teach write clauses.
        for (id, raw) in BUILTIN_SKILLS {
            assert!(!is_write_skill(id), "built-in skill '{id}' is a write skill");
            let upper = raw.to_uppercase();
            for clause in ["CREATE ", "MERGE ", "DELETE ", " SET ", "REMOVE ", "DROP "] {
                assert!(
                    !upper.contains(clause),
                    "built-in skill '{id}' must not contain write clause {clause:?}"
                );
            }
        }
    }

    #[test]
    fn builtin_skills_loads_expected_count() {
        let skills = builtin_skills();
        assert_eq!(skills.len(), BUILTIN_SKILLS.len());
        assert!(skills.contains_key("falkordb-fulltext-search"));
    }

    #[test]
    fn write_skill_denylist_matches_upstream_ids() {
        assert!(is_write_skill("create-range-indexes"));
        assert!(is_write_skill("use-merge-to-avoid-duplicates"));
        assert!(!is_write_skill("falkordb-index-aware-predicates"));
        assert!(!is_write_skill("match-patterns-and-return-projections"));
    }

    #[test]
    fn teaches_write_cypher_flags_write_code() {
        assert!(teaches_write_cypher("```cypher\nCREATE (n:X)\n```"));
        assert!(teaches_write_cypher("```\nMATCH (n) SET n.x = 1 RETURN n\n```"));
        assert!(teaches_write_cypher("```cypher\nMATCH (n) DETACH DELETE n\n```"));
    }

    #[test]
    fn teaches_write_cypher_ignores_prose_and_reads() {
        // Prose that merely mentions write clauses must not be flagged.
        assert!(!teaches_write_cypher(
            "Writes such as CREATE, SET, DELETE, MERGE are rejected by RO_QUERY."
        ));
        // Read-only code is not flagged.
        assert!(!teaches_write_cypher(
            "```cypher\nMATCH (n:Person) WHERE n.age > 30 RETURN n.name\n```"
        ));
        // Identifiers that contain a clause as a substring are not flagged.
        assert!(!teaches_write_cypher(
            "```cypher\nMATCH (n) RETURN n.subset, n.created_at\n```"
        ));
    }

    // -- Every kind of Markdown code block is scanned (#11)

    #[test]
    fn teaches_write_cypher_scans_tilde_fences() {
        assert!(teaches_write_cypher(
            "Example:\n~~~cypher\nMATCH (n) DETACH DELETE n\n~~~\n"
        ));
        assert!(teaches_write_cypher("~~~~\nCREATE (n:X)\n~~~~\n"));
    }

    #[test]
    fn teaches_write_cypher_scans_indented_code_blocks() {
        assert!(teaches_write_cypher("Run this:\n\n    MATCH (n) DETACH DELETE n\n"));
        assert!(teaches_write_cypher("Run this:\n\n\tMERGE (n:X)\n"));
    }

    #[test]
    fn teaches_write_cypher_still_ignores_prose_and_reads() {
        // Indented continuation of a paragraph is prose, not code (it can't start a code block).
        assert!(!teaches_write_cypher(
            "Writes such as CREATE or DELETE\n    are rejected in read-only mode.\n"
        ));
        assert!(!teaches_write_cypher(
            "~~~cypher\nMATCH (n) RETURN n\n~~~\nNote: SET is not allowed.\n"
        ));
        // A ``` line inside a ~~~ fence doesn't close it.
        assert!(teaches_write_cypher("~~~\n```\nCREATE (n)\n~~~\n"));
    }

    // -- Fences follow Markdown's rules for indentation and closing

    #[test]
    fn a_closing_fence_must_have_nothing_after_it() {
        assert!(teaches_write_cypher("```\n```not-a-closer\nCREATE (n)\n```\n"));
        assert!(teaches_write_cypher("~~~\n~~~ still code\nMATCH (n) DELETE n\n~~~\n"));
        assert!(!teaches_write_cypher(
            "~~~cypher\nMATCH (n) RETURN n\n~~~  \nNote: SET is not allowed.\n"
        ));
    }

    #[test]
    fn fences_indented_four_columns_are_code_not_fences() {
        assert!(!teaches_write_cypher("    ~~~\n\nNote: CREATE is forbidden.\n"));
        assert!(!teaches_write_cypher("\t```\n\nWrites such as DELETE are rejected.\n"));
        assert!(
            teaches_write_cypher("   ~~~\nCREATE (n)\n~~~\n"),
            "three spaces still open a fence"
        );
    }

    // -- List items, tab stops and headings

    #[test]
    fn teaches_write_cypher_scans_fences_inside_list_items() {
        assert!(teaches_write_cypher(
            "1. Example:\n    ```cypher\n    CREATE (n:X)\n    ```\n"
        ));
        assert!(teaches_write_cypher(
            "- Example:\n    ~~~\n    MATCH (n) DELETE n\n    ~~~\n"
        ));
    }

    #[test]
    fn teaches_write_cypher_counts_indentation_in_columns() {
        assert!(teaches_write_cypher("Example:\n\n \tCREATE (n:X)\n"));
        assert!(teaches_write_cypher("Example:\n\n  \tMERGE (n:X)\n"));
    }

    #[test]
    fn teaches_write_cypher_scans_indented_code_after_a_heading() {
        assert!(teaches_write_cypher("# Example\n    CREATE (n:X)\n"));
        assert!(!teaches_write_cypher(
            "Some prose about CREATE\n    continued here, not code.\n"
        ));
    }

    // -- Closers can't be indented code; the indented-fence exception is for list items only

    #[test]
    fn a_closer_indented_four_columns_deeper_is_code() {
        assert!(teaches_write_cypher("~~~\n    ~~~\nCREATE (n)\n~~~\n"));
        assert!(teaches_write_cypher("```\n        ```\nMATCH (n) DELETE n\n```\n"));
        assert!(
            teaches_write_cypher("   ~~~\n    ~~~\nCREATE (n)\n~~~\n"),
            "top-level closers allow at most three spaces"
        );
        assert!(
            !teaches_write_cypher("```example```\n\nNote: SET is forbidden.\n"),
            "inline code, not a fence"
        );
        assert!(teaches_write_cypher("```cypher\nCREATE (n)\n```\n"));
        assert!(
            teaches_write_cypher("~~~ a`b\nCREATE (n)\n~~~\n"),
            "tilde info strings may hold backticks"
        );
        assert!(!teaches_write_cypher(
            "   ~~~\nMATCH (n) RETURN n\n   ~~~\nNote: SET is not allowed.\n"
        ));
    }

    #[test]
    fn indented_fences_after_prose_are_not_fences() {
        assert!(!teaches_write_cypher(
            "Some prose\n    ~~~\nNote: SET is not allowed.\n"
        ));
        assert!(teaches_write_cypher(
            "1. Example:\n\n    ```cypher\n    CREATE (n:X)\n    ```\n"
        ));
        for item in ["- item", "* item", "+ item", "12. item", "3) item"] {
            assert!(list_marker_len(item).is_some(), "{item}");
        }
        for text in ["-item", "1.5 percent", "Note: x", "#1 rule"] {
            assert!(list_marker_len(text).is_none(), "{text}");
        }
    }

    // -- Only real headings end a paragraph

    #[test]
    fn only_atx_headings_end_a_paragraph() {
        assert!(!teaches_write_cypher(
            "Read-only notes\n    # comments\n    SET is forbidden.\n"
        ));
        assert!(!teaches_write_cypher(
            "Read-only notes\n#1 rule\n    SET is forbidden.\n"
        ));
        assert!(!teaches_write_cypher("Notes\n#hashtag\n    SET is forbidden.\n"));
        assert!(teaches_write_cypher("# Example\n    CREATE (n:X)\n"));
        assert!(teaches_write_cypher("###### Example\n    CREATE (n:X)\n"));
    }

    // -- Code blocks inside block quotes are scanned

    #[test]
    fn teaches_write_cypher_scans_code_in_block_quotes() {
        assert!(teaches_write_cypher("> Example:\n> ~~~cypher\n> CREATE (n)\n> ~~~\n"));
        assert!(teaches_write_cypher("> > ```\n> > MATCH (n) DELETE n\n> > ```\n"));
        assert!(teaches_write_cypher(">Example:\n>\n>     MERGE (n:X)\n"));
        assert!(!teaches_write_cypher(
            "> Writes such as CREATE are rejected.\n> ~~~\n> MATCH (n) RETURN n\n> ~~~\n"
        ));
    }

    #[test]
    fn a_fence_on_the_same_line_as_a_list_marker_is_read() {
        assert!(teaches_write_cypher("- ```cypher\n  CREATE (n)\n  ```\n"));
        assert!(teaches_write_cypher("> - ```\n>   CREATE (n)\n>   ```\n"));
        assert!(teaches_write_cypher("1. ~~~\n   MATCH (n) DELETE n\n   ~~~\n"));
        assert!(!teaches_write_cypher(
            "1. ~~~\n   MATCH (n) RETURN n\n   ~~~\nWrites such as DELETE are rejected.\n"
        ));
    }

    #[test]
    fn backticks_written_after_text_are_read() {
        assert!(teaches_write_cypher("Example: ```cypher\nCREATE (n)\n```\n"));
        assert!(teaches_write_cypher("Run ```CREATE (n)``` now"));
        // An unpaired ``` doesn't make the rest of the skill code.
        assert!(!teaches_write_cypher(
            "Use ``` for code.\nWrites such as DELETE are rejected.\n"
        ));
    }

    #[test]
    fn text_under_a_list_item_is_not_indented_code() {
        assert!(!teaches_write_cypher(
            "- Note:\n\n    Writes such as CREATE are rejected.\n"
        ));
        // Indented code inside an item starts four columns past the item's content.
        assert!(teaches_write_cypher("- Example:\n\n      CREATE (n:X)\n"));
        // A fence back at the margin ends the list, so an indented ~~~ after it isn't a fence.
        assert!(!teaches_write_cypher(
            "- item\n\n~~~\nMATCH (n) RETURN n\n~~~\n    ~~~\nNote: SET is not allowed.\n"
        ));
    }

    #[test]
    fn a_setext_heading_ends_its_paragraph() {
        assert!(teaches_write_cypher("Title\n=====\n    CREATE (n:X)\n"));
        assert!(teaches_write_cypher("Title\n-----\n    CREATE (n:X)\n"));
    }

    #[test]
    fn a_no_break_space_is_not_indentation() {
        assert!(!teaches_write_cypher(
            "\u{a0}~~~\nWrites such as DELETE are rejected.\n"
        ));
    }

    #[test]
    fn a_quote_marker_inside_a_top_level_fence_is_code() {
        // `> ~~~` is a line of the fence's code, so the fence stays open and CREATE is code.
        assert!(teaches_write_cypher("~~~\n> ~~~\nCREATE (n)\n~~~\n"));
        assert!(teaches_write_cypher("```\n> ```\nCREATE (n)\n```\n"));
        // A fence inside a quote ends with the quote; what follows is prose.
        assert!(!teaches_write_cypher(
            "> ~~~\n> MATCH (n) RETURN n\nWrites such as CREATE are rejected.\n"
        ));
    }

    #[test]
    fn a_list_marker_indented_as_code_is_code() {
        // Four columns at the margin make indented code, even when the line starts like a list item.
        assert!(teaches_write_cypher("Run:\n\n    1. CREATE (n:X)\n"));
        assert!(teaches_write_cypher("Run:\n\n    - step\n    MATCH (n) DELETE n\n"));
        // Inside a list item, code starts four columns past the item's content.
        assert!(teaches_write_cypher("- Example:\n\n      - CREATE (n:X)\n"));
        // A nested item is still an item, and text under it is not code.
        assert!(!teaches_write_cypher(
            "- Notes:\n  - nested\n\n    Writes such as CREATE are rejected.\n"
        ));
    }

    #[test]
    fn a_heading_at_the_margin_ends_a_list_item() {
        assert!(teaches_write_cypher("- item text\n# Example\n    CREATE (n:X)\n"));
        assert!(teaches_write_cypher(
            "1. item text\n## Example\n    MATCH (n) DELETE n\n"
        ));
        assert!(teaches_write_cypher("- item text\n---\n    CREATE (n:X)\n"));
        // Plain text at the margin still continues the item's paragraph.
        assert!(!teaches_write_cypher(
            "- item text\ncontinued\n    Writes such as CREATE are rejected.\n"
        ));
    }

    #[test]
    fn a_rule_written_with_spaces_is_not_a_list_item() {
        // `- - -` and `* * *` are rules, not nested list items, so code after them is code.
        assert!(teaches_write_cypher("Notes.\n\n- - -\n\n    CREATE (n:X)\n"));
        assert!(teaches_write_cypher("Notes.\n\n* * *\n\n    CREATE (n:X)\n"));
        assert!(teaches_write_cypher("- item text\n* * *\n    CREATE (n:X)\n"));
        assert!(teaches_write_cypher("- item text\n_ _ _\n    MATCH (n) DELETE n\n"));
        // A list item whose text merely starts with a dash is still an item.
        assert!(!teaches_write_cypher(
            "- - step one\n\n    Writes such as CREATE are rejected.\n"
        ));
    }
}
