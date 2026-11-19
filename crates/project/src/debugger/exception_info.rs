use anyhow::Result;
use dap::{Capabilities, ExceptionInfoArguments, ExceptionInfoResponse};

use super::dap_command::LocalDapCommand;

/// Asks the adapter what exception a stopped thread is stopped on.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct ExceptionInfoCommand {
    pub(crate) thread_id: i64,
}

impl LocalDapCommand for ExceptionInfoCommand {
    type Response = ExceptionInfoResponse;
    type DapRequest = dap::requests::ExceptionInfo;

    fn is_supported(capabilities: &Capabilities) -> bool {
        capabilities
            .supports_exception_info_request
            .unwrap_or_default()
    }

    fn to_dap(&self) -> <Self::DapRequest as dap::requests::Request>::Arguments {
        ExceptionInfoArguments {
            thread_id: self.thread_id,
        }
    }

    fn response_from_dap(
        &self,
        message: <Self::DapRequest as dap::requests::Request>::Response,
    ) -> Result<Self::Response> {
        Ok(message)
    }
}
