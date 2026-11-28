use std::fmt;

use serde::{
    de::{self, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_yaml::Value;

/// Static precedence group assigned to a custom guard definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuardPrecedence {
    OperatorFirst,
    ClientFirst,
}

/// Effective wire carrier for a route's guard selection.
///
/// `None` disables guard insertion only; client instructions still follow the
/// `system` baseline. Multi-message carriers prepend one guard message, while
/// single-slot carriers merge into an eligible leading instruction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuardCarrier {
    #[default]
    None,
    System,
    Developer,
    SingleSystem,
    SingleDeveloper,
}

impl GuardCarrier {
    /// Wire role of the synthesized client instruction for this carrier.
    ///
    /// Guard activation never changes an explicit client role; this baseline
    /// applies only to the internally synthesized leading instruction.
    pub const fn instruction_role(self) -> &'static str {
        match self {
            Self::Developer | Self::SingleDeveloper => "developer",
            Self::None | Self::System | Self::SingleSystem => "system",
        }
    }
}

/// Ordered guard activation list present at one configuration scope.
///
/// The enclosing configuration field is optional: absence inherits the parent
/// scope, while a present list replaces it. An empty present list explicitly
/// disables guards for that scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct GuardIdList(pub Vec<String>);

impl<'de> Deserialize<'de> for GuardIdList {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Deserializing through `Value` preserves the distinction between a
        // quoted `"null"`, an unquoted null and numeric or boolean scalars.
        // Typed YAML string parsing would coerce every scalar into a string.
        let value = Value::deserialize(deserializer)?;
        let Value::Sequence(items) = value else {
            return Err(<D::Error as de::Error>::custom("guards must be a sequence of guard ids"));
        };

        let mut ids = Vec::with_capacity(items.len());
        for item in items {
            let Value::String(id) = item else {
                return Err(<D::Error as de::Error>::custom(
                    "guard id lists must contain only strings",
                ));
            };
            ids.push(id);
        }

        Ok(Self(ids))
    }
}

/// Operator-authored static guard definition.
///
/// The body is deliberately redacted from `Debug` so configuration diagnostics
/// cannot copy operator text into logs or error chains.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptGuardDefinition {
    #[serde(deserialize_with = "strict_guard_string")]
    pub id: String,
    #[serde(deserialize_with = "strict_guard_precedence")]
    pub precedence: GuardPrecedence,
    #[serde(deserialize_with = "strict_guard_string")]
    pub text: String,
}

impl fmt::Debug for PromptGuardDefinition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PromptGuardDefinition")
            .field("id", &self.id)
            .field("precedence", &self.precedence)
            .field("text", &"<redacted>")
            .finish()
    }
}

/// Optional custom guard definitions under `llm.prompt_guards`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PromptGuardConfig {
    pub definitions: Vec<PromptGuardDefinition>,
}

impl<'de> Deserialize<'de> for PromptGuardConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct PromptGuardConfigVisitor;

        impl<'de> Visitor<'de> for PromptGuardConfigVisitor {
            type Value = PromptGuardConfig;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a prompt_guards map")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut definitions = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "definitions" => {
                            if definitions.is_some() {
                                return Err(<A::Error as de::Error>::custom(
                                    "duplicate prompt_guards field",
                                ));
                            }
                            definitions = Some(map.next_value::<PresentDefinitions>()?.0);
                        }
                        _ => {
                            return Err(<A::Error as de::Error>::custom(
                                "prompt_guards contains an unknown field",
                            ));
                        }
                    }
                }

                Ok(PromptGuardConfig { definitions: definitions.unwrap_or_default() })
            }
        }

        // `deserialize_map` treats a bare YAML key as an empty map. Using
        // `deserialize_any` keeps explicit null and wrong value types visible
        // to the visitor, while `next_value` still parses each definition
        // from its original mapping so duplicate fields are detected.
        deserializer.deserialize_any(PromptGuardConfigVisitor)
    }
}

struct PresentDefinitions(Vec<PromptGuardDefinition>);

impl<'de> Deserialize<'de> for PresentDefinitions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DefinitionsVisitor;

        impl<'de> Visitor<'de> for DefinitionsVisitor {
            type Value = Vec<PromptGuardDefinition>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence of guard definitions")
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut definitions = Vec::new();
                while let Some(definition) = sequence.next_element::<PromptGuardDefinition>()? {
                    definitions.push(definition);
                }
                Ok(definitions)
            }
        }

        deserializer.deserialize_any(DefinitionsVisitor).map(PresentDefinitions)
    }
}

/// Deserializes a present `llm.prompt_guards` map.
///
/// `PromptGuardConfig` parses the map itself so explicit null is rejected
/// rather than treated as an empty map by YAML's typed map deserializer.
pub(crate) fn present_prompt_guards<'de, D>(
    deserializer: D,
) -> Result<Option<PromptGuardConfig>, D::Error>
where
    D: Deserializer<'de>,
{
    PromptGuardConfig::deserialize(deserializer).map(Some)
}

/// Deserializes a present guard activation list.
pub(crate) fn present_guard_list<'de, D>(
    deserializer: D,
) -> Result<Option<GuardIdList>, D::Error>
where
    D: Deserializer<'de>,
{
    GuardIdList::deserialize(deserializer).map(Some)
}

/// Deserializes a present guard carrier using only the declared spellings.
pub(crate) fn present_guard_carrier<'de, D>(
    deserializer: D,
) -> Result<Option<GuardCarrier>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let Value::String(raw) = value else {
        return Err(<D::Error as de::Error>::custom(
            "guard_carrier must be one of none, system, developer, single-system or single-developer",
        ));
    };

    let carrier = match raw.as_str() {
        "none" => GuardCarrier::None,
        "system" => GuardCarrier::System,
        "developer" => GuardCarrier::Developer,
        "single-system" => GuardCarrier::SingleSystem,
        "single-developer" => GuardCarrier::SingleDeveloper,
        _ => {
            return Err(<D::Error as de::Error>::custom(
                "guard_carrier must be one of none, system, developer, single-system or single-developer",
            ));
        }
    };

    Ok(Some(carrier))
}

/// Requires a guard definition field to be an actual YAML string.
fn strict_guard_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::String(value) => Ok(value),
        _ => Err(<D::Error as de::Error>::custom(
            "guard definition fields must be strings",
        )),
    }
}

/// Requires a guard definition precedence to be one of the declared strings.
fn strict_guard_precedence<'de, D>(deserializer: D) -> Result<GuardPrecedence, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let Value::String(value) = value else {
        return Err(<D::Error as de::Error>::custom(
            "guard precedence must be operator-first or client-first",
        ));
    };

    match value.as_str() {
        "operator-first" => Ok(GuardPrecedence::OperatorFirst),
        "client-first" => Ok(GuardPrecedence::ClientFirst),
        _ => Err(<D::Error as de::Error>::custom(
            "guard precedence must be operator-first or client-first",
        )),
    }
}

#[cfg(test)]
#[path = "guards_tests.rs"]
mod tests;
