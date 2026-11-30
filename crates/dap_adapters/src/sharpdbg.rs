use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use collections::HashMap;
use dap::{StartDebuggingRequestArguments, adapters::DebugTaskDefinition};
use gpui::AsyncApp;
use std::path::{Path, PathBuf};
use task::{DebugScenario, ZedDebugConfig};
use util::ResultExt as _;

use crate::*;

/// SharpDbg, built from the local fork. Runs as `dotnet SharpDbg.Cli.dll --interpreter=vscode`.
pub struct SharpDbgDebugAdapter;

impl SharpDbgDebugAdapter {
    pub const ADAPTER_NAME: &'static str = "sharpdbg";
    const DEFAULT_DLL: &'static str = "Projects/sharpdbg-fork/dist/SharpDbg.Cli.dll";
    const BUNDLED_DLL: &'static str = "sharpdbg/SharpDbg.Cli.dll";
}

/// Checks whether the configured, bundled or default (`~/Projects/sharpdbg-fork/dist/SharpDbg.Cli.dll`)
/// SharpDbg binary exists on disk before a caller spawns a process with `VSTEST_HOST_DEBUG=1`.
pub fn sharpdbg_available(user_installed_path: Option<PathBuf>) -> Result<()> {
    locate_binary(user_installed_path, bundled_binary(), paths::home_dir()).map(|_| ())
}

/// The SharpDbg the release bundle ships: `Contents/Resources/sharpdbg` in the macOS app,
/// `sharpdbg` beside the executable elsewhere.
fn bundled_binary() -> Option<PathBuf> {
    let executable = std::env::current_exe().log_err()?;
    Some(bundled_binary_for(&executable))
}

fn bundled_binary_for(executable: &Path) -> PathBuf {
    let directory = executable.parent().unwrap_or(Path::new(""));
    let resources = if cfg!(target_os = "macos") {
        directory.join("../Resources")
    } else {
        directory.to_path_buf()
    };
    resources.join(SharpDbgDebugAdapter::BUNDLED_DLL)
}

/// Where `dotnet` is when it is not on `PATH`, as it is for an app started from the Dock.
fn dotnet_locations(home: &Path) -> [PathBuf; 3] {
    [
        PathBuf::from("/usr/local/share/dotnet/dotnet"),
        PathBuf::from("/opt/homebrew/share/dotnet/dotnet"),
        home.join(".dotnet/dotnet"),
    ]
}

fn locate_dotnet(on_path: Option<PathBuf>, locations: &[PathBuf]) -> Option<PathBuf> {
    on_path.or_else(|| locations.iter().find(|location| location.exists()).cloned())
}

fn locate_binary(
    user_installed_path: Option<PathBuf>,
    bundled: Option<PathBuf>,
    home: &Path,
) -> Result<PathBuf> {
    let binary = user_installed_path
        .or_else(|| bundled.filter(|bundled| bundled.exists()))
        .unwrap_or_else(|| home.join(SharpDbgDebugAdapter::DEFAULT_DLL));
    if !binary.exists() {
        bail!(
            "SharpDbg was not found at {}. Build it with `dotnet publish src/SharpDbg.Cli -c Release -o dist` in ~/Projects/sharpdbg-fork, or set dap.sharpdbg.binary",
            binary.display()
        );
    }
    Ok(binary)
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
        let home = paths::home_dir();
        let binary = locate_binary(user_installed_path, bundled_binary(), home)?;
        let dotnet = locate_dotnet(
            delegate.which("dotnet".as_ref()).await,
            &dotnet_locations(home),
        );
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

    // The manifest is a file that exists wherever the tests run; it stands in for an adapter binary.
    fn existing_file() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")
    }

    #[test]
    fn a_missing_default_binary_names_the_path_and_the_setting() {
        let error = locate_binary(None, None, Path::new("/nonexistent/home"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "SharpDbg was not found at /nonexistent/home/Projects/sharpdbg-fork/dist/SharpDbg.Cli.dll"
            ),
            "{error}"
        );
        assert!(error.contains("dap.sharpdbg.binary"), "{error}");
    }

    #[test]
    fn the_binary_setting_replaces_the_default_path() {
        let binary = locate_binary(
            Some(existing_file()),
            Some(PathBuf::from("/nonexistent/bundle/SharpDbg.Cli.dll")),
            Path::new("/nonexistent/home"),
        )
        .unwrap();
        assert_eq!(binary, existing_file());

        let error = locate_binary(
            Some(PathBuf::from("/nonexistent/custom/SharpDbg.Cli.dll")),
            Some(existing_file()),
            Path::new("/nonexistent/home"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("SharpDbg was not found at /nonexistent/custom/SharpDbg.Cli.dll"),
            "{error}"
        );
    }

    #[test]
    fn the_bundled_binary_comes_before_the_home_default_when_it_exists() {
        let binary =
            locate_binary(None, Some(existing_file()), Path::new("/nonexistent/home")).unwrap();
        assert_eq!(binary, existing_file());

        let error = locate_binary(
            None,
            Some(PathBuf::from("/nonexistent/bundle/SharpDbg.Cli.dll")),
            Path::new("/nonexistent/home"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("/nonexistent/home/Projects/sharpdbg-fork/dist/SharpDbg.Cli.dll"),
            "{error}"
        );
    }

    #[test]
    fn the_bundled_binary_sits_in_the_app_resources_on_macos_and_beside_the_exe_elsewhere() {
        let bundled = bundled_binary_for(Path::new("/Apps/Zedi Sharpi.app/Contents/MacOS/zed"));
        if cfg!(target_os = "macos") {
            assert_eq!(
                bundled,
                Path::new(
                    "/Apps/Zedi Sharpi.app/Contents/MacOS/../Resources/sharpdbg/SharpDbg.Cli.dll"
                )
            );
        } else {
            assert_eq!(
                bundled,
                Path::new("/Apps/Zedi Sharpi.app/Contents/MacOS/sharpdbg/SharpDbg.Cli.dll")
            );
        }
    }

    #[test]
    fn dotnet_on_path_wins_and_known_locations_are_the_fallback() {
        let on_path = PathBuf::from("/on/path/dotnet");
        let missing = [PathBuf::from("/nonexistent/dotnet")];
        assert_eq!(
            locate_dotnet(Some(on_path.clone()), &[existing_file()]),
            Some(on_path)
        );
        assert_eq!(
            locate_dotnet(None, &[missing[0].clone(), existing_file()]),
            Some(existing_file())
        );
        assert_eq!(locate_dotnet(None, &missing), None);
    }

    #[test]
    fn the_home_relative_location_is_joined_to_the_home_directory() {
        let locations = dotnet_locations(Path::new("/Users/someone"));
        assert!(locations.iter().all(|location| location.is_absolute()));
        assert_eq!(locations[2], Path::new("/Users/someone/.dotnet/dotnet"));
    }

    #[gpui::test]
    async fn get_binary_uses_the_settings_and_the_worktree_root(cx: &mut gpui::TestAppContext) {
        let adapter = SharpDbgDebugAdapter;
        let definition = DebugTaskDefinition {
            label: "test".into(),
            adapter: SharpDbgDebugAdapter::ADAPTER_NAME.into(),
            config: json!({ "request": "launch", "program": "App.dll" }),
            tcp_connection: None,
        };
        let binary = adapter
            .get_binary(
                &test_mocks::MockDelegate::new(),
                &definition,
                Some(existing_file()),
                Some(vec!["--engineLogging=/tmp/log".into()]),
                Some(
                    [("SHARPDBG_TEST".to_string(), "1".to_string())]
                        .into_iter()
                        .collect(),
                ),
                &mut cx.to_async(),
            )
            .await
            .unwrap();
        assert_eq!(
            binary.command.as_deref(),
            Some(existing_file().to_str().unwrap())
        );
        assert_eq!(
            binary.arguments,
            ["--interpreter=vscode", "--engineLogging=/tmp/log"]
        );
        assert_eq!(
            binary.envs.get("SHARPDBG_TEST").map(String::as_str),
            Some("1")
        );
        assert_eq!(binary.cwd.as_deref(), Some(Path::new("/tmp/test")));
        assert_eq!(binary.request_args.configuration["cwd"], "/tmp/test");
    }

    #[gpui::test]
    async fn get_binary_reports_a_missing_binary(cx: &mut gpui::TestAppContext) {
        let definition = DebugTaskDefinition {
            label: "test".into(),
            adapter: SharpDbgDebugAdapter::ADAPTER_NAME.into(),
            config: json!({ "request": "launch", "program": "App.dll" }),
            tcp_connection: None,
        };
        let error = SharpDbgDebugAdapter
            .get_binary(
                &test_mocks::MockDelegate::new(),
                &definition,
                Some(PathBuf::from("/nonexistent/custom/SharpDbg.Cli.dll")),
                None,
                None,
                &mut cx.to_async(),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("SharpDbg was not found at"), "{error}");
    }
}
