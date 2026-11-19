use anyhow::{Context as _, Result, bail};
use serde_json_lenient::{Map, Value};

use crate::xml::strip_bom;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchProfile {
    pub name: String,
    pub command_name: Option<String>,
    /// Raw, may hold several URLs separated by `;`.
    pub application_url: Option<String>,
    /// File order.
    pub environment_variables: Vec<(String, String)>,
    /// Absent means `false`.
    pub launch_browser: bool,
    pub launch_url: Option<String>,
    pub command_line_args: Option<String>,
    pub working_directory: Option<String>,
}

impl LaunchProfile {
    pub fn application_urls(&self) -> Vec<&str> {
        self.application_url
            .as_deref()
            .map(|urls| {
                urls.split(';')
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Profiles in file order. The files are JSONC in practice: comments, trailing commas and a
/// UTF-8 BOM are accepted.
pub fn parse_launch_settings(text: &str) -> Result<Vec<LaunchProfile>> {
    let value: Value = serde_json_lenient::from_str(strip_bom(text))
        .context("launchSettings.json is not valid JSON")?;
    let Value::Object(root) = value else {
        bail!("launchSettings.json top level is not an object");
    };
    match root.get("profiles") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(profiles)) => profiles
            .iter()
            .map(|(name, profile)| match profile {
                Value::Object(profile) => Ok(read_profile(name, profile)),
                _ => bail!("launch profile {name:?} is not an object"),
            })
            .collect(),
        Some(_) => bail!("\"profiles\" is not an object"),
    }
}

fn read_profile(name: &str, profile: &Map<String, Value>) -> LaunchProfile {
    let string_field = |key: &str| match profile.get(key) {
        Some(Value::String(value)) => Some(value.clone()),
        _ => None,
    };
    let environment_variables = match profile.get("environmentVariables") {
        Some(Value::Object(variables)) => variables
            .iter()
            .filter_map(|(key, value)| {
                let value = match value {
                    Value::String(value) => value.clone(),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    Value::Null => String::new(),
                    Value::Array(_) | Value::Object(_) => return None,
                };
                Some((key.clone(), value))
            })
            .collect(),
        _ => Vec::new(),
    };
    LaunchProfile {
        name: name.to_string(),
        command_name: string_field("commandName"),
        application_url: string_field("applicationUrl"),
        environment_variables,
        launch_browser: matches!(profile.get("launchBrowser"), Some(Value::Bool(true))),
        launch_url: string_field("launchUrl"),
        command_line_args: string_field("commandLineArgs"),
        working_directory: string_field("workingDirectory"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::truncations;
    use pretty_assertions::assert_eq;

    // source: vs-core-api-net11/VendorCoreApi/Properties/launchSettings.json (working tree of
    // vs-core-api-net11 on 2026-11-18, file unchanged from HEAD, starts with a UTF-8 BOM); copied
    // from zed-dotnet-plan/design/fixtures/W0/launchSettings.VendorCoreApi.json
    const VENDOR_CORE_API: &str = include_str!("../fixtures/launchSettings.VendorCoreApi.json");
    // source: vs-core-api-net11/VendorSmart.Core.Api.AppHost/Properties/launchSettings.json
    // (working tree of vs-core-api-net11 on 2026-11-18, file unchanged from HEAD); copied from
    // zed-dotnet-plan/design/fixtures/W0/launchSettings.AppHost.json
    const APP_HOST: &str = include_str!("../fixtures/launchSettings.AppHost.json");

    #[test]
    fn parse_launch_settings_real_vendorcoreapi_with_bom() {
        assert!(VENDOR_CORE_API.starts_with('\u{feff}'));

        let profiles = parse_launch_settings(VENDOR_CORE_API).unwrap();

        assert_eq!(
            profiles,
            [LaunchProfile {
                name: "VendorCoreApi".to_string(),
                command_name: Some("Project".to_string()),
                application_url: Some("http://localhost:5000".to_string()),
                environment_variables: vec![(
                    "ASPNETCORE_ENVIRONMENT".to_string(),
                    "Development".to_string()
                )],
                launch_browser: true,
                launch_url: Some("scalar/v1".to_string()),
                command_line_args: None,
                working_directory: None,
            }]
        );
    }

    #[test]
    fn parse_launch_settings_real_apphost_two_profiles_in_order() {
        let profiles = parse_launch_settings(APP_HOST).unwrap();

        assert_eq!(
            profiles
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>(),
            ["https", "http"]
        );
        let https = &profiles[0];
        assert_eq!(
            https.application_urls(),
            ["https://localhost:17162", "http://localhost:15299"]
        );
        assert_eq!(https.environment_variables.len(), 5);
        assert_eq!(
            https
                .environment_variables
                .first()
                .map(|(name, _)| name.as_str()),
            Some("ASPNETCORE_ENVIRONMENT")
        );
        assert_eq!(
            https
                .environment_variables
                .last()
                .map(|(name, _)| name.as_str()),
            Some("ASPIRE_RESOURCE_SERVICE_ENDPOINT_URL")
        );
        assert_eq!(profiles[1].application_urls(), ["http://localhost:15299"]);
        assert!(https.launch_browser);
    }

    #[test]
    fn parse_launch_settings_synthetic_comments_and_trailing_commas() {
        // synthetic
        let text = r#"{
            // line comment
            "profiles": {
                /* block comment */
                "a": {
                    "commandName": "Project",
                    "environmentVariables": { "X": "1", },
                },
            },
        }"#;
        let profiles = parse_launch_settings(text).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(
            profiles[0].environment_variables,
            [("X".to_string(), "1".to_string())]
        );
    }

    #[test]
    fn parse_launch_settings_synthetic_scalar_env_values_become_strings() {
        // synthetic
        let text = r#"{"profiles":{"a":{"environmentVariables":{"A":2,"B":true,"C":null,"D":[1],"E":"s"}}}}"#;
        let profiles = parse_launch_settings(text).unwrap();
        assert_eq!(
            profiles[0].environment_variables,
            [
                ("A".to_string(), "2".to_string()),
                ("B".to_string(), "true".to_string()),
                ("C".to_string(), String::new()),
                ("E".to_string(), "s".to_string()),
            ]
        );
    }

    #[test]
    fn parse_launch_settings_synthetic_all_fields() {
        // synthetic
        let text = r#"{"profiles":{"IIS":{
            "commandName":"IISExpress",
            "commandLineArgs":"--flag value",
            "workingDirectory":"bin",
            "launchUrl":"swagger",
            "launchBrowser":false,
            "applicationUrl":" http://a ; ;http://b ",
            "executablePath":"ignored",
            "hotReloadEnabled":true
        }}}"#;
        let profile = parse_launch_settings(text).unwrap().remove(0);
        assert_eq!(profile.command_name.as_deref(), Some("IISExpress"));
        assert_eq!(profile.command_line_args.as_deref(), Some("--flag value"));
        assert_eq!(profile.working_directory.as_deref(), Some("bin"));
        assert_eq!(profile.launch_url.as_deref(), Some("swagger"));
        assert!(!profile.launch_browser);
        assert_eq!(profile.application_urls(), ["http://a", "http://b"]);
        assert_eq!(profile.environment_variables, Vec::new());
    }

    #[test]
    fn parse_launch_settings_without_profiles_is_empty() {
        // synthetic
        for text in ["{}", "{\"iisSettings\":{}}", "{\"profiles\":null}"] {
            assert_eq!(parse_launch_settings(text).unwrap(), Vec::new(), "{text}");
        }
    }

    #[test]
    fn parse_launch_settings_rejects_malformed_input() {
        // synthetic
        let deep = "[".repeat(10_000);
        for text in [
            "",
            "{\"profiles\": {\"a\": {",
            "[1,2]",
            "{\"profiles\": []}",
            "{\"profiles\": {\"a\": 5}}",
            deep.as_str(),
        ] {
            assert!(
                parse_launch_settings(text).is_err(),
                "expected an error for {:?}",
                text.chars().take(30).collect::<String>()
            );
        }
        for fixture in [VENDOR_CORE_API, APP_HOST] {
            for truncated in truncations(fixture, 17) {
                let _ = parse_launch_settings(truncated);
            }
        }
    }
}
