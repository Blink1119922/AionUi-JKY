use super::*;
use aionui_api_types::{DriverModelMode, TeamDriverOption, TeamDriverOptions};

pub(crate) enum SlotModel {
    Selected(String),
    AssistantDefault(String),
    BackendDefault(String),
}

impl SlotModel {
    pub(super) fn into_runtime_model(self) -> String {
        match self {
            Self::Selected(model) | Self::AssistantDefault(model) | Self::BackendDefault(model) => model,
        }
    }

    pub(crate) fn selection<'a>(&'a self, requested: &'a str) -> &'a str {
        match self {
            Self::Selected(model) => model,
            _ => requested,
        }
    }

    // ACP resolves the assistant default when it creates the snapshot. AionRS needs a
    // concrete provider/model pair in the create request.
    pub(crate) fn conversation_seed<'a>(&'a self, requested: &'a str, backend: &str) -> &'a str {
        match self {
            Self::AssistantDefault(_) if backend != "aionrs" => requested,
            Self::Selected(model) | Self::AssistantDefault(model) | Self::BackendDefault(model) => model,
        }
    }
}

impl TeamSessionService {
    pub async fn driver_options(
        &self,
        user_id: &str,
        assistant_id: Option<&str>,
    ) -> Result<TeamDriverOptions, TeamError> {
        let profiles = match assistant_id {
            Some(id) => self.assistant_catalog.driver_profiles(user_id, id).await?,
            None => None,
        };
        let drivers = [
            ("codex", "Codex"),
            ("antigravity", "Antigravity"),
            ("claude", "Claude"),
            ("aionrs", "AionRS"),
        ]
        .into_iter()
        .map(|(backend, label)| {
            let profile = profiles.as_ref().and_then(|p| p.profiles.get(backend));
            TeamDriverOption {
                driver_id: backend.into(),
                backend: backend.into(),
                label: label.into(),
                team_supported: true,
                in_place_switch_supported: backend != "aionrs",
                is_assistant_default: profiles.as_ref().is_some_and(|p| p.default_driver == backend),
                has_custom_rule: profile.is_some_and(|p| p.has_custom_rule),
                default_model_mode: profile.map(|p| p.default_model_mode).unwrap_or_default(),
                default_model_value: profile.and_then(|p| p.default_model_value.clone()),
            }
        })
        .collect();
        Ok(TeamDriverOptions { drivers })
    }

    pub(super) async fn resolve_slot_model(
        &self,
        user_id: &str,
        assistant_id: Option<&str>,
        backend: Option<&str>,
        requested: &str,
    ) -> Result<SlotModel, TeamError> {
        if let Some(model) = aionui_common::ModelSelectionKind::explicit(Some(requested)) {
            return Ok(SlotModel::Selected(model.into()));
        }
        let Some(assistant_id) = assistant_id else {
            return Ok(SlotModel::BackendDefault(
                self.default_model_for_backend(user_id, backend.unwrap_or_default())
                    .await
                    .unwrap_or_else(|| requested.into()),
            ));
        };
        let default_driver = self
            .resolve_team_selectable_assistant(user_id, assistant_id)
            .await?
            .backend;
        let driver = backend.unwrap_or(&default_driver);
        let profile = self
            .assistant_catalog
            .driver_profiles(user_id, assistant_id)
            .await?
            .and_then(|mut profiles| profiles.profiles.remove(driver));
        if let Some(model) = profile
            .filter(|p| p.default_model_mode == DriverModelMode::Fixed)
            .and_then(|p| p.default_model_value)
        {
            return Ok(SlotModel::Selected(model));
        }
        if driver == default_driver
            && let Some(model) = self
                .assistant_catalog
                .assistant_default_model(user_id, assistant_id)
                .await?
        {
            return Ok(SlotModel::AssistantDefault(model));
        }
        if driver == default_driver
            && let Some(definition) = self
                .assistant_definition_repo
                .get_by_assistant_id_for_user(user_id, assistant_id)
                .await?
            && definition.default_model_mode == "fixed"
            && let Some(model) = definition.default_model_value
        {
            return Ok(SlotModel::AssistantDefault(model));
        }
        let fallback = self.default_model_for_backend(user_id, driver).await;
        Ok(match fallback {
            Some(model) if driver != default_driver => SlotModel::Selected(model),
            model => SlotModel::BackendDefault(model.unwrap_or_else(|| requested.into())),
        })
    }
}
