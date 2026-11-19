use anyhow::{Context as _, Result, bail};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, Visitor},
};
use serde_json_lenient::{Map, Value};

use crate::xml::strip_bom;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchProfile {
    pub name: String,
    pub command_name: Option<String>,
    /// Raw, may hold several URLs separated by `;`.
    pub application_url: Option<String>,
    /// File order. A value that is not a string is converted (numbers, booleans, null) or dropped
    /// (arrays, objects); `non_string_environment_variables` names those.
    pub environment_variables: Vec<(String, String)>,
    /// Names of the `environmentVariables` whose JSON value is not a string. `dotnet run` refuses
    /// a profile with such a variable and runs the app without the profile.
    pub non_string_environment_variables: Vec<String>,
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
/// UTF-8 BOM are accepted. A profile name that occurs twice gives two profiles, because
/// `dotnet run` rejects such a file and the caller has to see both.
pub fn parse_launch_settings(text: &str) -> Result<Vec<LaunchProfile>> {
    let value: Value = serde_json_lenient::from_str(strip_bom(text))
        .context("launchSettings.json is not valid JSON")?;
    let Value::Object(root) = value else {
        bail!("launchSettings.json top level is not an object");
    };
    match root.get("profiles") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(profiles)) => {
            let mut parsed = profiles
                .iter()
                .map(|(name, profile)| match profile {
                    Value::Object(profile) => Ok(read_profile(name, profile)),
                    _ => bail!("launch profile {name:?} is not an object"),
                })
                .collect::<Result<Vec<_>>>()?;
            // The map keeps the last value of a repeated key, so the earlier ones are added back
            // as copies: only the names matter for what is done with them.
            for name in repeated_profile_names(text) {
                if let Some(profile) = parsed.iter().find(|profile| profile.name == name).cloned() {
                    parsed.push(profile);
                }
            }
            Ok(parsed)
        }
        Some(_) => bail!("\"profiles\" is not an object"),
    }
}

/// Names that occur more than once among the keys of `profiles`, once per extra occurrence.
fn repeated_profile_names(text: &str) -> Vec<String> {
    struct File(Vec<String>);
    struct ProfileKeys(Vec<String>);

    impl<'de> Deserialize<'de> for File {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Root;
            impl<'de> Visitor<'de> for Root {
                type Value = File;
                fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                    formatter.write_str("a launchSettings object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<File, A::Error> {
                    let mut keys = Vec::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if key == "profiles" {
                            keys = map
                                .next_value::<Option<ProfileKeys>>()?
                                .map_or_else(Vec::new, |keys| keys.0);
                        } else {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                    Ok(File(keys))
                }
            }
            deserializer.deserialize_map(Root)
        }
    }

    impl<'de> Deserialize<'de> for ProfileKeys {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Keys;
            impl<'de> Visitor<'de> for Keys {
                type Value = ProfileKeys;
                fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                    formatter.write_str("an object of profiles")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ProfileKeys, A::Error> {
                    let mut keys = Vec::new();
                    while let Some((key, IgnoredAny)) = map.next_entry::<String, IgnoredAny>()? {
                        keys.push(key);
                    }
                    Ok(ProfileKeys(keys))
                }
            }
            deserializer.deserialize_map(Keys)
        }
    }

    let Ok(File(keys)) = serde_json_lenient::from_str::<File>(strip_bom(text)) else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    keys.into_iter()
        .filter(|key| !seen.insert(key.clone()))
        .collect()
}

fn read_profile(name: &str, profile: &Map<String, Value>) -> LaunchProfile {
    let string_field = |key: &str| match profile.get(key) {
        Some(Value::String(value)) => Some(value.clone()),
        _ => None,
    };
    let mut non_string_environment_variables = Vec::new();
    let environment_variables = match profile.get("environmentVariables") {
        Some(Value::Object(variables)) => variables
            .iter()
            .filter_map(|(key, value)| {
                let converted = match value {
                    Value::String(value) => return Some((key.clone(), value.clone())),
                    Value::Number(number) => Some(number.to_string()),
                    Value::Bool(flag) => Some(flag.to_string()),
                    Value::Null => Some(String::new()),
                    Value::Array(_) | Value::Object(_) => None,
                };
                non_string_environment_variables.push(key.clone());
                Some((key.clone(), converted?))
            })
            .collect(),
        _ => Vec::new(),
    };
    LaunchProfile {
        name: name.to_string(),
        command_name: string_field("commandName"),
        application_url: string_field("applicationUrl"),
        environment_variables,
        non_string_environment_variables,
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
                non_string_environment_variables: Vec::new(),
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
    fn parse_launch_settings_names_the_variables_that_are_not_strings() {
        // synthetic: `dotnet run` refuses a profile whose variable is a number, a boolean, null, an
        // array or an object ("could not be converted to System.String")
        let text = r#"{"profiles":{"a":{"environmentVariables":{"A":2,"B":true,"C":null,"D":[1],"E":"s","F":{}}}}}"#;

        let profiles = parse_launch_settings(text).unwrap();

        assert_eq!(
            profiles[0].non_string_environment_variables,
            ["A", "B", "C", "D", "F"]
        );
    }

    #[test]
    fn parse_launch_settings_gives_a_profile_per_occurrence_of_a_repeated_name() {
        // synthetic: `dotnet run` rejects a file with a repeated profile name; the later value wins
        // in the JSON map, so the earlier occurrences are returned as copies of it
        let text = r#"{"profiles":{"a":{"commandName":"Project"},"b":{},"a":{"commandName":"Project","commandLineArgs":"last"}}}"#;

        let profiles = parse_launch_settings(text).unwrap();

        assert_eq!(
            profiles
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "a"]
        );
        assert_eq!(profiles[2].command_line_args.as_deref(), Some("last"));
    }

    #[test]
    fn parse_launch_settings_keeps_unique_names_once_and_ignores_a_repeated_other_key() {
        // synthetic
        let text = r#"{"x":1,"x":2,"profiles":{"a":{},"b":{}},"iisSettings":{"a":1,"a":2}}"#;

        let profiles = parse_launch_settings(text).unwrap();

        assert_eq!(profiles.len(), 2);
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
