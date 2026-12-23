pub const UI_PLACEHOLDER_MODEL: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSelectionKind<'a> {
    Unselected,
    LegacyUiPlaceholder,
    Explicit(&'a str),
}

impl<'a> ModelSelectionKind<'a> {
    pub fn classify(model: Option<&'a str>) -> Self {
        let Some(model) = model else { return Self::Unselected };
        match model.trim() {
            "" => Self::Unselected,
            UI_PLACEHOLDER_MODEL => Self::LegacyUiPlaceholder,
            trimmed => Self::Explicit(trimmed),
        }
    }

    pub fn explicit(model: Option<&'a str>) -> Option<&'a str> {
        match Self::classify(model) {
            Self::Explicit(id) => Some(id),
            Self::Unselected | Self::LegacyUiPlaceholder => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ModelSelectionKind;

    #[test]
    fn only_blank_and_legacy_placeholder_are_implicit() {
        assert_eq!(ModelSelectionKind::classify(None), ModelSelectionKind::Unselected);
        assert_eq!(
            ModelSelectionKind::classify(Some(" \t")),
            ModelSelectionKind::Unselected
        );
        assert_eq!(
            ModelSelectionKind::classify(Some(" default ")),
            ModelSelectionKind::LegacyUiPlaceholder
        );
        assert_eq!(ModelSelectionKind::explicit(Some("Default")), Some("Default"));
        assert_eq!(ModelSelectionKind::explicit(Some(" model-A ")), Some("model-A"));
    }
}
