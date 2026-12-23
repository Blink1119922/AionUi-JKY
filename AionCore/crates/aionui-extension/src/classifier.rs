//! Assistant source classification + rule/skill dispatch traits used by
//! `skill_routes` to route rule-md / skill-md reads/writes to the correct
//! source (built-in file, extension resolution, or user-writable directory).
//!
//! These traits live in `aionui-extension` (not `aionui-assistant`) so
//! `skill_routes` can depend on them without pulling `aionui-assistant` into
//! the dependency graph; the concrete implementation ships from
//! `aionui-assistant::AssistantService`.

use aionui_api_types::AssistantSource;

use crate::error::ExtensionError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveRuleSource {
    DriverSpecific,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRule {
    pub content: String,
    pub source: EffectiveRuleSource,
    pub sha256: String,
}

impl EffectiveRule {
    pub fn new(content: String, source: EffectiveRuleSource) -> Self {
        use sha2::{Digest, Sha256};
        let sha256 = hex::encode(Sha256::digest(content.as_bytes()));
        Self {
            content,
            source,
            sha256,
        }
    }
}

/// Classify an assistant id into its source (builtin / extension / user).
#[async_trait::async_trait]
pub trait AssistantClassifier: Send + Sync {
    /// Return the source of the assistant. Callers treat `User` as "not
    /// known to builtins or extensions"; confirming existence in the user
    /// table is the repository's job.
    async fn classify(&self, id: &str) -> AssistantSource;
}

/// Always returns `User`. Useful as a default when no classifier is wired
/// (the skill routes then keep the legacy source-agnostic behavior).
pub struct DefaultUserClassifier;

#[async_trait::async_trait]
impl AssistantClassifier for DefaultUserClassifier {
    async fn classify(&self, _id: &str) -> AssistantSource {
        AssistantSource::User
    }
}

/// Source-dispatched read/write access for assistant rule/skill md files.
///
/// Implemented by `aionui_assistant::AssistantService`; depended on by
/// `skill_routes` so the existing `/api/skills/assistant-rule/*` and
/// `/api/skills/assistant-skill/*` endpoints dispatch per source.
#[async_trait::async_trait]
pub trait AssistantRuleDispatcher: Send + Sync {
    async fn read_rule(&self, user_id: &str, id: &str, locale: Option<&str>) -> Result<String, ExtensionError>;
    async fn read_effective_rule(
        &self,
        user_id: &str,
        id: &str,
        _driver_id: Option<&str>,
        locale: Option<&str>,
    ) -> Result<EffectiveRule, ExtensionError> {
        let content = self.read_rule(user_id, id, locale).await?;
        Ok(EffectiveRule::new(content, EffectiveRuleSource::Default))
    }
    async fn write_rule(
        &self,
        user_id: &str,
        id: &str,
        locale: Option<&str>,
        content: &str,
    ) -> Result<(), ExtensionError>;
    async fn delete_rule(&self, user_id: &str, id: &str) -> Result<bool, ExtensionError>;

    async fn read_skill(&self, user_id: &str, id: &str, locale: Option<&str>) -> Result<String, ExtensionError>;
    async fn write_skill(
        &self,
        user_id: &str,
        id: &str,
        locale: Option<&str>,
        content: &str,
    ) -> Result<(), ExtensionError>;
    async fn delete_skill(&self, user_id: &str, id: &str) -> Result<bool, ExtensionError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    // A pre-driver dispatcher implements only the original operations.
    struct LegacyDispatcher;

    #[async_trait::async_trait]
    impl AssistantRuleDispatcher for LegacyDispatcher {
        async fn read_rule(&self, user: &str, id: &str, locale: Option<&str>) -> Result<String, ExtensionError> {
            match (user, id, locale) {
                ("owner", "assistant", Some("zh-CN")) => Ok("abc".into()),
                _ => Err(ExtensionError::NotFound(id.into())),
            }
        }
        async fn write_rule(&self, _: &str, _: &str, _: Option<&str>, _: &str) -> Result<(), ExtensionError> {
            unreachable!()
        }
        async fn delete_rule(&self, _: &str, _: &str) -> Result<bool, ExtensionError> {
            unreachable!()
        }
        async fn read_skill(&self, _: &str, _: &str, _: Option<&str>) -> Result<String, ExtensionError> {
            unreachable!()
        }
        async fn write_skill(&self, _: &str, _: &str, _: Option<&str>, _: &str) -> Result<(), ExtensionError> {
            unreachable!()
        }
        async fn delete_skill(&self, _: &str, _: &str) -> Result<bool, ExtensionError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn legacy_dispatcher_forwards_owner_assistant_and_locale_to_default_rule() {
        let dispatcher: &dyn AssistantRuleDispatcher = &LegacyDispatcher;
        let rule = dispatcher
            .read_effective_rule("owner", "assistant", Some("codex"), Some("zh-CN"))
            .await
            .unwrap();
        assert_eq!(rule.content, "abc");
        assert_eq!(rule.source, EffectiveRuleSource::Default);
        assert_eq!(
            rule.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(matches!(
            dispatcher
                .read_effective_rule("other", "assistant", None, Some("zh-CN"))
                .await,
            Err(ExtensionError::NotFound(_))
        ));
    }
}
