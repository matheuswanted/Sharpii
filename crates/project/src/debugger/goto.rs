use anyhow::Result;
use dap::{Capabilities, GotoArguments, GotoTarget, GotoTargetsArguments, Source};

use super::dap_command::LocalDapCommand;

/// Asks the adapter where "set next statement" can land for a line of a source file.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct GotoTargetsCommand {
    pub(crate) source: Source,
    /// One-based, as `lines_start_at1` was set in `initialize`.
    pub(crate) line: u64,
}

impl LocalDapCommand for GotoTargetsCommand {
    type Response = Vec<GotoTarget>;
    type DapRequest = dap::requests::GotoTargets;

    fn is_supported(capabilities: &Capabilities) -> bool {
        capabilities
            .supports_goto_targets_request
            .unwrap_or_default()
    }

    fn to_dap(&self) -> <Self::DapRequest as dap::requests::Request>::Arguments {
        GotoTargetsArguments {
            source: self.source.clone(),
            line: self.line,
            column: None,
        }
    }

    fn response_from_dap(
        &self,
        message: <Self::DapRequest as dap::requests::Request>::Response,
    ) -> Result<Self::Response> {
        Ok(message.targets)
    }
}

/// Moves the next statement of a stopped thread to a target from `GotoTargetsCommand`.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct GotoCommand {
    pub(crate) thread_id: i64,
    pub(crate) target_id: u64,
}

impl LocalDapCommand for GotoCommand {
    type Response = ();
    type DapRequest = dap::requests::Goto;

    fn is_supported(capabilities: &Capabilities) -> bool {
        capabilities
            .supports_goto_targets_request
            .unwrap_or_default()
    }

    fn to_dap(&self) -> <Self::DapRequest as dap::requests::Request>::Arguments {
        GotoArguments {
            thread_id: self.thread_id,
            target_id: self.target_id,
        }
    }

    fn response_from_dap(
        &self,
        _message: <Self::DapRequest as dap::requests::Request>::Response,
    ) -> Result<Self::Response> {
        Ok(())
    }
}
