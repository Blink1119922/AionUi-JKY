//! Shared option names, in deterministic read priority.
use std::collections::HashMap;

pub const EFFORT_CONFIG_KEY: &str = "effort";
const KEYS: [&str; 5] = [
    "thought_level",
    "reasoning_effort",
    EFFORT_CONFIG_KEY,
    "thinking_budget",
    "thinking",
];

pub fn is_thought_level_config_key(key: &str) -> bool {
    KEYS.contains(&key)
}

fn extract<'a>(lookup: impl Fn(&str) -> Option<&'a str>) -> Option<String> {
    KEYS.into_iter()
        .find_map(|key| lookup(key).map(str::trim).filter(|value| !value.is_empty()))
        .map(str::to_owned)
}

pub fn extract_thought_level_from_config_options(options: &serde_json::Value) -> Option<String> {
    extract(|key| options.get(key)?.as_str())
}

pub fn extract_thought_level_from_map(options: &HashMap<String, String>) -> Option<String> {
    extract(|key| options.get(key).map(String::as_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_have_stable_priority_and_ignore_blank_or_non_string_values() {
        let mut options = serde_json::json!({"thinking":" t ", "thinking_budget":"b","effort":"e","reasoning_effort":"r","thought_level":"l"});
        for (key, value) in [
            ("thought_level", "l"),
            ("reasoning_effort", "r"),
            ("effort", "e"),
            ("thinking_budget", "b"),
            ("thinking", "t"),
        ] {
            assert!(is_thought_level_config_key(key));
            assert_eq!(
                extract_thought_level_from_config_options(&options).as_deref(),
                Some(value)
            );
            assert_eq!(
                extract_thought_level_from_map(&serde_json::from_value(options.clone()).unwrap()).as_deref(),
                Some(value)
            );
            options[key] = serde_json::json!(" ");
        }
        options["effort"] = serde_json::json!(false);
        assert_eq!(extract_thought_level_from_config_options(&options), None);
    }
}
