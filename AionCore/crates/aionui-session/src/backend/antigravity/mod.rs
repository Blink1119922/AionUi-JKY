//! Antigravity (`agy` CLI) direct-CLI backend.
//!
//! Process model: ONE agy process per turn. agy has no `--input-format` (its
//! flag set is validated by Go's `flag` package, so an unknown flag is a hard
//! error — verified), which rules out the persistent-stdin FIFO shape the
//! claude lane uses. Multi-turn continuity comes from `--conversation <id>`,
//! which agy resumes from its own on-disk conversation store.
//!
//! Wire shapes here are verified against captured samples in
//! `~/aion/protocols/samples/antigravity-cli/1.1.8/`.

pub(crate) mod acp;
mod argv;
pub(crate) mod attempt;
/// i18n key for the "some steps in this turn did not take effect" notice,
/// interpolating `{{count}}`. agy-specific: no other backend reports steps that
/// silently failed while the turn still ends in success.
pub(crate) const CODE_STEPS_FAILED: &str = "ANTIGRAVITY_STEPS_FAILED";

mod conn;
pub(super) mod models;
pub use conn::store_models as store_antigravity_models;
mod skills;
mod translate;
mod wire;

#[cfg(test)]
pub(crate) use acp::reset_probed_transport_hint_for_test;
pub use acp::{
    AntigravityTransport, ENV_ANTIGRAVITY_LEGACY_CLI, ENV_ANTIGRAVITY_TEAM_MCP, antigravity_acp_capabilities,
    antigravity_acp_connection, antigravity_acp_dialect, antigravity_legacy_override_enabled,
    antigravity_resolved_backend_capabilities, antigravity_team_mcp_enabled, build_antigravity_acp_argv,
    current_antigravity_transport_sync, prepare_antigravity_spawn_env, resolve_antigravity_transport,
    resolve_antigravity_transport_from_version,
};
pub use conn::{AntigravityConnection, AntigravitySessionBackend, antigravity_capabilities};
