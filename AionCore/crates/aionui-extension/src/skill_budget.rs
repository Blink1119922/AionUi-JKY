//! Shared budget and renderer for the first-turn index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillIndex {
    pub name: String,
    pub description: String,
}

fn index_line(name: &str, description: &str) -> String {
    format!("- **{name}**: {}", truncate_description(description))
}
pub fn index_line_chars(name: &str, description: &str) -> usize {
    // Every skill is followed by a newline, including the last skill.
    index_line(name, description).chars().count() + 1
}
pub fn measure_skills_index_block_chars(skills: &[SkillIndex]) -> usize {
    if skills.is_empty() {
        0
    } else {
        fixed_chars()
            + skills
                .iter()
                .map(|s| index_line_chars(&s.name, &s.description))
                .sum::<usize>()
    }
}
pub fn fixed_chars() -> usize {
    build_skills_index_text(&[SkillIndex {
        name: String::new(),
        description: String::new(),
    }])
    .chars()
    .count()
        - index_line_chars("", "")
}
/// Per-skill description budget, in CHARS.
///
/// The injection block was measured at roughly 1545 characters with a SINGLE
/// 687-character description accounting for 47% of it. 200 keeps every compliant
/// description intact (the well-behaved builtins sit at 133-142) and cuts only
/// the genuinely oversized ones.
///
/// Truncating is safe only BECAUSE channel A exists: an agent that sees a cut
/// description and suspects the skill is relevant can fetch the full text with
/// `skills show`. Without that escape hatch, truncation would degrade the
/// agent's ability to decide when a skill applies.
const DESCRIPTION_CHAR_BUDGET: usize = 200;

pub fn truncate_description(description: &str) -> String {
    // chars(), not bytes: a byte slice would split a multi-byte codepoint and
    // produce invalid UTF-8 for any non-ASCII description.
    if description.chars().count() <= DESCRIPTION_CHAR_BUDGET {
        return description.to_owned();
    }
    let mut out: String = description.chars().take(DESCRIPTION_CHAR_BUDGET).collect();
    out.push('…');
    out
}

/// Build the skills index block injected for `injected`-mode agents.
///
/// Two channels are offered and the AGENT chooses. We deliberately do not try to
/// predict whether it can execute commands: permission mode (plan / read-only)
/// is agent-side runtime state that no CLI capability query exposes. Channel B
/// requires no vendor capability at all, which is what makes it a true fallback,
/// and channel A is listed first because it is a normal tool call rather than
/// text-matching plus an extra turn.
pub fn build_skills_index_text(skills: &[SkillIndex]) -> String {
    if skills.is_empty() {
        return String::new();
    }

    // Sorted: the upstream discovery returns from a HashMap, so without this the
    // same conversation could be injected a differently-ordered block on each
    // open -- churning the agent's context for no reason and defeating any
    // prefix caching.
    let mut ordered: Vec<&SkillIndex> = skills.iter().collect();
    ordered.sort_by(|a, b| a.name.cmp(&b.name));

    let mut lines = Vec::with_capacity(ordered.len() + 5);
    lines.push("## Available Skills".to_string());
    lines.push(String::new());
    for skill in ordered {
        lines.push(index_line(&skill.name, &skill.description));
    }
    lines.push(String::new());
    // These command lines are the CONTRACT, not prose: both subcommands read their
    // arguments as a JSON object on STDIN and reject positional arguments outright
    // (`aionui-app/src/cli.rs` declares them as argument-less variants). An earlier
    // wording taught `skills show <name>`, which cost live agents three to five
    // failed tool calls each before they guessed the real shape -- and `--help` did
    // not mention stdin either, so the obvious self-service path was a dead end.
    // `skills_cli_commands_in_the_index_are_parseable` in `aionui-app` pins the two
    // sides together so they cannot drift apart again.
    lines.push(
        "To get a skill's full content, prefer running \
         `printf '%s' '{\"name\":\"<name>\"}' | \"$AIONUI_HELPER_BIN\" skills show` — it also \
         returns the skill's absolute directory, and \
         `printf '%s' '{\"path\":\"<name>/<relative-path>\"}' | \"$AIONUI_HELPER_BIN\" skills cat` \
         reads its supplementary files. Both read their arguments as a JSON object on stdin and \
         take no positional arguments; run `\"$AIONUI_HELPER_BIN\" skills capabilities` for the \
         full contract."
            .to_string(),
    );
    lines.push(
        "If you cannot execute commands, output `[LOAD_SKILL: <name>]` in your response instead \
         and the content will be provided on the next turn."
            .to_string(),
    );

    lines.join("\n")
}

#[test]
fn measured_chars_match_rendered_index() {
    for size in [0, 1, 199, 200, 201, 1000] {
        let list = vec![
            SkillIndex {
                name: "中文".into(),
                description: "🔵".repeat(size),
            },
            SkillIndex {
                name: "a".into(),
                description: "a".into(),
            },
        ];
        assert_eq!(
            measure_skills_index_block_chars(&list),
            build_skills_index_text(&list).chars().count()
        );
        assert_eq!(
            truncate_description(&list[0].description).chars().count(),
            size.min(201)
        );
    }
    assert_eq!(measure_skills_index_block_chars(&[]), 0);
}
