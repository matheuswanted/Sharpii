use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use collections::HashMap;
use dap::{StartDebuggingRequestArguments, adapters::DebugTaskDefinition};
use gpui::AsyncApp;
use std::path::{Path, PathBuf};
use task::{DebugScenario, ZedDebugConfig};

use crate::*;

/// SharpDbg, built from the local fork. Runs as `dotnet SharpDbg.Cli.dll --interpreter=vscode`.
#[derive(Default)]
pub(crate) struct SharpDbgDebugAdapter;

impl SharpDbgDebugAdapter {
    const ADAPTER_NAME: &'static str = "sharpdbg";
    const DEFAULT_DLL: &'static str = "Projects/sharpdbg-fork/dist/SharpDbg.Cli.dll";
    const DOTNET_LOCATIONS: [&'static str; 3] = [
        "/usr/local/share/dotnet/dotnet",
        "/opt/homebrew/share/dotnet/dotnet",
        ".dotnet/dotnet",
    ];
}

/// What to spawn: a `.dll` runs under `dotnet`, anything else is an executable.
fn adapter_command(
    binary: &Path,
    dotnet: Option<PathBuf>,
    user_args: Vec<String>,
) -> Result<(String, Vec<String>)> {
    let is_dll = binary
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("dll"));
    let mut arguments = Vec::new();
    let command = if is_dll {
        let dotnet =
            dotnet.context("Could not find dotnet; install the .NET SDK or put it on PATH")?;
        arguments.push(binary.to_string_lossy().into_owned());
        dotnet.to_string_lossy().into_owned()
    } else {
        binary.to_string_lossy().into_owned()
    };
    arguments.push("--interpreter=vscode".to_string());
    arguments.extend(user_args);
    Ok((command, arguments))
}

#[async_trait(?Send)]
impl DebugAdapter for SharpDbgDebugAdapter {
    fn name(&self) -> DebugAdapterName {
        DebugAdapterName(Self::ADAPTER_NAME.into())
    }

    async fn config_from_zed_format(&self, zed_scenario: ZedDebugConfig) -> Result<DebugScenario> {
        let mut config = serde_json::Map::default();
        match &zed_scenario.request {
            dap::DebugRequest::Launch(launch) => {
                config.insert("request".into(), "launch".into());
                config.insert("program".into(), launch.program.clone().into());
                if !launch.args.is_empty() {
                    config.insert("args".into(), launch.args.clone().into());
                }
                if !launch.env.is_empty() {
                    config.insert("env".into(), launch.env_json());
                }
                if let Some(cwd) = launch.cwd.as_ref() {
                    config.insert("cwd".into(), cwd.to_string_lossy().into_owned().into());
                }
                if let Some(stop_on_entry) = zed_scenario.stop_on_entry {
                    config.insert("stopAtEntry".into(), stop_on_entry.into());
                }
            }
            dap::DebugRequest::Attach(attach) => {
                let process_id = attach
                    .process_id
                    .context("Attach needs a process id; pick a process in the attach list")?;
                config.insert("request".into(), "attach".into());
                config.insert("processId".into(), process_id.into());
            }
        }
        Ok(DebugScenario {
            adapter: zed_scenario.adapter,
            label: zed_scenario.label,
            build: None,
            config: serde_json::Value::Object(config),
            tcp_connection: None,
        })
    }

    fn dap_schema(&self) -> serde_json::Value {
        json!({
            "oneOf": [
                {
                    "allOf": [
                        {
                            "type": "object",
                            "required": ["request"],
                            "properties": { "request": { "type": "string", "enum": ["launch"] } }
                        },
                        {
                            "type": "object",
                            "required": ["program"],
                            "properties": {
                                "program": {
                                    "type": "string",
                                    "description": "Path to the .dll to run with dotnet, or to an executable."
                                },
                                "args": { "type": "array", "items": { "type": "string" }, "default": [] },
                                "cwd": { "type": "string", "description": "Working directory of the program." },
                                "env": { "type": "object", "additionalProperties": { "type": "string" } },
                                "stopAtEntry": { "type": "boolean", "default": false },
                                "justMyCode": { "type": "boolean", "default": true },
                                "console": {
                                    "type": "string",
                                    "enum": ["internalConsole", "integratedTerminal", "externalTerminal"],
                                    "default": "internalConsole"
                                }
                            }
                        }
                    ]
                },
                {
                    "allOf": [
                        {
                            "type": "object",
                            "required": ["request"],
                            "properties": { "request": { "type": "string", "enum": ["attach"] } }
                        },
                        {
                            "type": "object",
                            "required": ["processId"],
                            "properties": {
                                "processId": { "type": "integer", "description": "Id of the .NET process to attach to." },
                                "justMyCode": { "type": "boolean", "default": true }
                            }
                        }
                    ]
                }
            ]
        })
    }

    async fn get_binary(
        &self,
        delegate: &Arc<dyn DapDelegate>,
        config: &DebugTaskDefinition,
        user_installed_path: Option<PathBuf>,
        user_args: Option<Vec<String>>,
        user_env: Option<HashMap<String, String>>,
        _: &mut AsyncApp,
    ) -> Result<DebugAdapterBinary> {
        let binary =
            user_installed_path.unwrap_or_else(|| paths::home_dir().join(Self::DEFAULT_DLL));
        if !binary.exists() {
            bail!(
                "SharpDbg was not found at {}. Build it with `dotnet publish src/SharpDbg.Cli -c Release -o dist` in ~/Projects/sharpdbg-fork, or set dap.sharpdbg.binary",
                binary.display()
            );
        }

        let dotnet = match delegate.which("dotnet".as_ref()).await {
            Some(dotnet) => Some(dotnet),
            None => Self::DOTNET_LOCATIONS
                .iter()
                .map(|location| {
                    let location = Path::new(location);
                    if location.is_absolute() {
                        location.to_path_buf()
                    } else {
                        paths::home_dir().join(location)
                    }
                })
                .find(|candidate| candidate.exists()),
        };
        let (command, arguments) = adapter_command(&binary, dotnet, user_args.unwrap_or_default())?;

        let mut configuration = config.config.clone();
        if let Some(configuration) = configuration.as_object_mut() {
            configuration
                .entry("cwd")
                .or_insert_with(|| delegate.worktree_root_path().to_string_lossy().into());
        }

        let mut envs = delegate.shell_env().await;
        envs.extend(user_env.unwrap_or_default());

        Ok(DebugAdapterBinary {
            command: Some(command),
            arguments,
            envs,
            cwd: Some(delegate.worktree_root_path().to_path_buf()),
            connection: None,
            request_args: StartDebuggingRequestArguments {
                request: self.request_kind(&config.config).await?,
                configuration,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dll_runs_under_dotnet_with_the_interpreter_flag() {
        let (command, arguments) = adapter_command(
            Path::new("/fork/dist/SharpDbg.Cli.dll"),
            Some(PathBuf::from("/usr/local/share/dotnet/dotnet")),
            vec!["--engineLogging=/tmp/log".into()],
        )
        .unwrap();
        assert_eq!(command, "/usr/local/share/dotnet/dotnet");
        assert_eq!(
            arguments,
            [
                "/fork/dist/SharpDbg.Cli.dll",
                "--interpreter=vscode",
                "--engineLogging=/tmp/log"
            ]
        );
    }

    #[test]
    fn dll_without_dotnet_is_an_error_that_says_so() {
        let error = adapter_command(Path::new("/fork/dist/SharpDbg.Cli.dll"), None, vec![])
            .unwrap_err()
            .to_string();
        assert!(error.contains("Could not find dotnet"), "{error}");
    }

    fn zed_config(request: dap::DebugRequest, stop_on_entry: Option<bool>) -> ZedDebugConfig {
        ZedDebugConfig {
            label: "Debug".into(),
            adapter: SharpDbgDebugAdapter::ADAPTER_NAME.into(),
            request,
            stop_on_entry,
        }
    }

    #[test]
    fn launch_config_maps_program_args_env_cwd_and_stop_on_entry() {
        let launch = task::LaunchRequest {
            program: "/app/bin/Debug/net11.0/VendorCoreApi.dll".into(),
            cwd: Some(PathBuf::from("/app")),
            args: vec!["--urls".into(), "http://localhost:5000".into()],
            env: [(
                "ASPNETCORE_ENVIRONMENT".to_string(),
                "Development".to_string(),
            )]
            .into_iter()
            .collect(),
        };
        let scenario = futures::executor::block_on(
            SharpDbgDebugAdapter
                .config_from_zed_format(zed_config(dap::DebugRequest::Launch(launch), Some(true))),
        )
        .unwrap();
        assert_eq!(scenario.adapter.as_ref(), "sharpdbg");
        assert_eq!(
            scenario.config,
            json!({
                "request": "launch",
                "program": "/app/bin/Debug/net11.0/VendorCoreApi.dll",
                "args": ["--urls", "http://localhost:5000"],
                "env": { "ASPNETCORE_ENVIRONMENT": "Development" },
                "cwd": "/app",
                "stopAtEntry": true
            })
        );
    }

    #[test]
    fn launch_config_leaves_out_what_was_not_given() {
        let launch = task::LaunchRequest {
            program: "App.dll".into(),
            cwd: None,
            args: vec![],
            env: Default::default(),
        };
        let scenario = futures::executor::block_on(
            SharpDbgDebugAdapter
                .config_from_zed_format(zed_config(dap::DebugRequest::Launch(launch), None)),
        )
        .unwrap();
        assert_eq!(
            scenario.config,
            json!({ "request": "launch", "program": "App.dll" })
        );
    }

    #[test]
    fn attach_config_maps_the_process_id() {
        let scenario =
            futures::executor::block_on(SharpDbgDebugAdapter.config_from_zed_format(zed_config(
                dap::DebugRequest::Attach(task::AttachRequest {
                    process_id: Some(4242),
                }),
                None,
            )))
            .unwrap();
        assert_eq!(
            scenario.config,
            json!({ "request": "attach", "processId": 4242 })
        );
    }

    #[test]
    fn attach_without_a_process_id_is_an_error() {
        let error =
            futures::executor::block_on(SharpDbgDebugAdapter.config_from_zed_format(zed_config(
                dap::DebugRequest::Attach(task::AttachRequest { process_id: None }),
                None,
            )))
            .unwrap_err()
            .to_string();
        assert!(error.contains("process id"), "{error}");
    }

    #[test]
    fn schema_has_a_launch_and_an_attach_variant() {
        let schema = SharpDbgDebugAdapter.dap_schema();
        let variants = schema["oneOf"].as_array().unwrap();
        assert_eq!(variants.len(), 2);
        assert_eq!(
            variants[0]["allOf"][0]["properties"]["request"]["enum"],
            json!(["launch"])
        );
        assert_eq!(
            variants[1]["allOf"][0]["properties"]["request"]["enum"],
            json!(["attach"])
        );
    }

    #[test]
    fn executable_runs_directly() {
        let (command, arguments) =
            adapter_command(Path::new("/fork/dist/SharpDbg.Cli"), None, vec![]).unwrap();
        assert_eq!(command, "/fork/dist/SharpDbg.Cli");
        assert_eq!(arguments, ["--interpreter=vscode"]);
    }
}
