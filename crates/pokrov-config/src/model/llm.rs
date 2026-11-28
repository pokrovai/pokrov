use std::{
    collections::{btree_map, BTreeMap},
    fmt,
    ops::{Deref, DerefMut},
};

use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};

use super::guards::{
    present_guard_carrier, present_guard_list, present_prompt_guards, GuardCarrier, GuardIdList,
    PromptGuardConfig,
};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmConfig {
    pub providers: Vec<LlmProviderConfig>,
    pub routes: Vec<LlmRouteConfig>,
    pub defaults: LlmDefaultsConfig,
    /// Optional operator-authored definitions; presence alone activates nothing.
    #[serde(default, deserialize_with = "present_prompt_guards")]
    pub prompt_guards: Option<PromptGuardConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmProviderConfig {
    pub id: String,
    pub base_url: String,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub upstream_path: Option<String>,
    #[serde(default)]
    pub auth: LlmProviderAuthConfig,
    #[serde(default = "default_llm_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_llm_retry_budget")]
    pub retry_budget: u8,
    /// Ordered activation list inherited by routes without their own list.
    #[serde(default, deserialize_with = "present_guard_list")]
    pub guards: Option<GuardIdList>,
    /// Provider-level carrier overridden by a route declaration.
    #[serde(default, deserialize_with = "present_guard_carrier")]
    pub guard_carrier: Option<GuardCarrier>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmProviderAuthConfig {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub headers: ProviderHeaders,
}

impl Default for LlmProviderAuthConfig {
    fn default() -> Self {
        Self { api_key: String::new(), headers: ProviderHeaders::default() }
    }
}

/// Static upstream provider headers keyed by exact configured header name.
///
/// Deserialization rejects duplicate exact keys because `BTreeMap` would
/// otherwise silently keep only the last value and hide a config error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ProviderHeaders(BTreeMap<String, String>);

impl Deref for ProviderHeaders {
    type Target = BTreeMap<String, String>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ProviderHeaders {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<BTreeMap<String, String>> for ProviderHeaders {
    fn from(headers: BTreeMap<String, String>) -> Self {
        Self(headers)
    }
}

impl<'a> IntoIterator for &'a ProviderHeaders {
    type Item = (&'a String, &'a String);
    type IntoIter = btree_map::Iter<'a, String, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'de> Deserialize<'de> for ProviderHeaders {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ProviderHeadersVisitor;

        impl<'de> Visitor<'de> for ProviderHeadersVisitor {
            type Value = ProviderHeaders;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map of HTTP header names to secret references")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut headers = BTreeMap::new();
                while let Some((name, value)) = map.next_entry::<String, String>()? {
                    if headers.insert(name.clone(), value).is_some() {
                        return Err(de::Error::custom(format!(
                            "duplicate provider auth header key '{name}'"
                        )));
                    }
                }

                Ok(ProviderHeaders(headers))
            }
        }

        deserializer.deserialize_map(ProviderHeadersVisitor)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmRouteConfig {
    pub model: String,
    pub provider_id: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub output_sanitization: Option<bool>,
    /// Ordered activation list; a present list replaces inherited scopes.
    #[serde(default, deserialize_with = "present_guard_list")]
    pub guards: Option<GuardIdList>,
    /// Route-level carrier overriding the provider carrier.
    #[serde(default, deserialize_with = "present_guard_carrier")]
    pub guard_carrier: Option<GuardCarrier>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmDefaultsConfig {
    pub profile_id: String,
    pub output_sanitization: bool,
    /// Ordered activation list used when neither the route nor its provider sets one.
    #[serde(default, deserialize_with = "present_guard_list")]
    pub guards: Option<GuardIdList>,
    #[serde(default = "default_stream_sanitization_max_buffer_bytes")]
    pub stream_sanitization_max_buffer_bytes: usize,
}

fn default_true() -> bool {
    true
}

fn default_llm_timeout_ms() -> u64 {
    30_000
}

fn default_llm_retry_budget() -> u8 {
    0
}

fn default_stream_sanitization_max_buffer_bytes() -> usize {
    1024 * 1024
}
