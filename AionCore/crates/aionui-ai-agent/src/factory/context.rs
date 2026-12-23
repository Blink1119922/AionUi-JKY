//! Workspace information shared across factory builders. The conversation
//! domain has already decoded raw DB state into typed context before this
//! layer sees it.

use crate::error::AgentError;
use crate::session_context::AgentSessionContext;
use crate::team_seat::{TeamSeatIdentity, TeamSeatRegistry};
use std::sync::Arc;

pub(super) struct FactoryContext {
    pub conversation_id: String,
    pub user_id: String,
    pub workspace: String,
    pub is_custom_workspace: bool,
    pub runtime_env: Vec<(String, String)>,
    pub(super) seat: Option<TeamSeatIdentity>,
}

impl FactoryContext {
    pub(super) fn team_mcp_provider(
        &self,
        registry: &Arc<TeamSeatRegistry>,
        config: Option<&aionui_api_types::TeamMcpStdioConfig>,
        private_claim: bool,
    ) -> Option<aionui_session::DynamicMcpServer> {
        let config = config?.clone();
        let seat = self.seat.clone()?;
        let registry = registry.clone();
        Some(aionui_session::DynamicMcpServer::new(move || {
            let config = registry.runtime_mcp_config(&seat, &config, private_claim)?;
            Some(crate::session_agent::team_mcp_server_spec(&config, private_claim))
        }))
    }

    pub(super) fn hydrate_team_mcp(
        &self,
        registry: &TeamSeatRegistry,
        config: &mut Option<aionui_api_types::TeamMcpStdioConfig>,
    ) {
        *config = self
            .seat
            .as_ref()
            .zip(config.as_ref())
            .and_then(|(seat, config)| registry.runtime_mcp_config(seat, config, false));
    }

    pub async fn resolve(context: &AgentSessionContext) -> Result<Self, AgentError> {
        Ok(Self {
            conversation_id: context.conversation.conversation_id.clone(),
            user_id: context.conversation.user_id.clone(),
            workspace: context.workspace.path.clone(),
            is_custom_workspace: context.workspace.is_custom,
            runtime_env: context.runtime_env.clone(),
            seat: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_context::{
        AcpSessionBuildContext, AgentSessionContext, AgentSessionKind, ConversationContext, WorkspaceContext,
    };
    use aionui_common::{AgentType, ProviderWithModel};

    #[tokio::test]
    async fn resolve_preserves_runtime_env() {
        let context = AgentSessionContext {
            conversation: ConversationContext {
                conversation_id: "conv-1".into(),
                user_id: "user-1".into(),
                agent_type: AgentType::Acp,
                source: None,
            },
            workspace: WorkspaceContext {
                path: "/tmp/workspace".into(),
                stored_path: "/tmp/workspace".into(),
                is_custom: true,
            },
            model: ProviderWithModel {
                provider_id: "provider".into(),
                model: "model".into(),
                use_model: None,
            },
            skills: vec![],
            runtime_env: vec![("AIONUI_USER_ID".into(), "user-1".into())],
            team: None,
            kind: AgentSessionKind::Acp(Box::new(AcpSessionBuildContext {
                config: Default::default(),
                team: None,
                belongs_to_team: false,
                session_id: None,
                session_snapshot: None,
                anchor_ticket: None,
            })),
        };

        let ctx = FactoryContext::resolve(&context).await.unwrap();

        assert_eq!(
            ctx.runtime_env,
            vec![("AIONUI_USER_ID".to_owned(), "user-1".to_owned())]
        );
    }
}
