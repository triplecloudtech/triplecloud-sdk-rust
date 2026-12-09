//! Parameters as code declares them: the reads a call is served from its decision, the refused
//! declarations, and the schema the customer's CI publishes, checked as the control plane checks
//! it.

mod support;

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use triplecloud_evaluator::{context::RequestContext, snapshot::Snapshot};
use triplecloud_sdk::{
    decision::ServedConfig,
    parameters::{
        DeclarationError, DefaultReason, Parameter, ParameterSet, RESERVED_PREFIX, SCHEMA_DIALECT,
        ValueSource,
    },
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
struct Sampling {
    temperature: f64,
    top_p: f64,
}

/// What a call is served for `support-agent` from a bundle whose document is `document`.
fn served(document: &str) -> ServedConfig {
    let snapshot = Snapshot::from_payload(&support::payload(3, document)).unwrap();
    let decision = snapshot.evaluate(&["support-agent"], &RequestContext::new(), None);
    ServedConfig::from_outcome(decision.configs()[0].outcome())
}

fn temperature() -> Parameter<f64> {
    Parameter::new("temperature", 0.2).call_scoped()
}

#[test]
fn a_read_serves_the_override_or_the_default_with_its_reason() {
    let evaluated = served(r#"{"parameters": {"temperature": 0.9, "model": 7}, "studies": []}"#);
    let cases = [
        (
            "no decision",
            None,
            0.2,
            ValueSource::Default(DefaultReason::NoDecision),
        ),
        (
            "not in bundle",
            Some(ServedConfig::NotInBundle),
            0.2,
            ValueSource::Default(DefaultReason::NotInBundle),
        ),
        (
            "invalid document",
            Some(served(r#"{"parameters": 1}"#)),
            0.2,
            ValueSource::Default(DefaultReason::InvalidDocument),
        ),
        (
            "overridden",
            Some(evaluated.clone()),
            0.9,
            ValueSource::Override,
        ),
    ];
    for (case, decision, value, source) in cases {
        let read = temperature().read(decision.as_ref());
        assert_eq!((read.value, read.source), (value, source), "{case}");
    }

    let not_overridden = Parameter::new("max_tokens", 512_u32).read(Some(&evaluated));
    assert_eq!(not_overridden.value, 512);
    assert_eq!(
        not_overridden.source,
        ValueSource::Default(DefaultReason::NotOverridden)
    );

    // The document says `model` is a number; the code now declares a string.
    let mismatch = Parameter::new("model", "gpt-5".to_owned()).read(Some(&evaluated));
    assert_eq!(mismatch.value, "gpt-5");
    assert_eq!(
        mismatch.source,
        ValueSource::Default(DefaultReason::OverrideMismatch)
    );
}

#[test]
fn a_read_of_a_structured_parameter_takes_the_whole_override() {
    let evaluated = served(
        r#"{"parameters": {"sampling": {"temperature": 0.7, "top_p": 0.5}}, "studies": []}"#,
    );
    let sampling = Parameter::new(
        "sampling",
        Sampling {
            temperature: 0.2,
            top_p: 1.0,
        },
    );

    let read = sampling.read(Some(&evaluated));

    assert_eq!(
        read.value,
        Sampling {
            temperature: 0.7,
            top_p: 0.5
        }
    );
    assert_eq!(read.source, ValueSource::Override);
}

#[test]
fn a_served_config_keeps_the_version_and_what_each_study_did() {
    let evaluated = served(
        r#"{"parameters": {"temperature": 0.2}, "studies": [{
            "name": "hot", "unit": "trace", "layer": "calls", "salt": "s",
            "fallback": {"exclude": true},
            "arms": [{"name": "hot", "slots": [0, 10000], "parameters": {"temperature": 1.5}}]
        }]}"#,
    );

    let ServedConfig::Evaluated(config) = &evaluated else {
        panic!("the document evaluates: {evaluated:?}");
    };
    assert_eq!(config.version_id(), "v3");
    assert!(!config.is_pinned());
    assert_eq!(config.studies().len(), 1);
    // The request names no trace, and the study excludes requests without its unit.
    assert_eq!(config.studies()[0].study(), "hot");
    assert_eq!(config.studies()[0].arm(), None);
    assert_eq!(evaluated.version_id(), Some("v3"));
    assert_eq!(ServedConfig::NotInBundle.version_id(), None);
}

#[test]
fn a_declaration_is_refused_for_an_empty_reserved_or_repeated_name() {
    let mut set = ParameterSet::new("support-agent");
    set.declare(&temperature()).unwrap();

    let cases = [
        ("", DeclarationError::EmptyName),
        (
            "tc.endpoints",
            DeclarationError::Reserved("tc.endpoints".to_owned()),
        ),
        ("tc.mine", DeclarationError::Reserved("tc.mine".to_owned())),
        (
            "temperature",
            DeclarationError::Duplicate("temperature".to_owned()),
        ),
    ];
    for (name, expected) in cases {
        assert_eq!(
            set.declare(&Parameter::new(name, 1.0)).unwrap_err(),
            expected,
            "{name:?}"
        );
    }
    // Only the prefix is reserved: a name that merely contains it is the customer's.
    set.declare(&Parameter::new("router.tc.weight", 1.0))
        .unwrap();
}

#[test]
fn a_default_that_does_not_serialize_is_refused() {
    let mut set = ParameterSet::new("support-agent");
    // JSON object keys are strings; a byte-vector key has no JSON form.
    let default = BTreeMap::from([(vec![1_u8], 1_u8)]);

    let error = set
        .declare(&Parameter::with_schema("by_bytes", default, Map::new()))
        .unwrap_err();

    assert!(
        matches!(&error, DeclarationError::Default { name, .. } if name == "by_bytes"),
        "{error:?}"
    );
    assert!(!set.declares("by_bytes"));
}

#[test]
fn every_set_declares_the_sdk_parameters() {
    let set = ParameterSet::new("support-agent");

    let names: Vec<_> = set.names().collect();

    assert_eq!(
        names,
        [
            "tc.endpoints",
            "tc.guards",
            "tc.prices",
            "tc.rate_limits",
            "tc.region",
            "tc.retry_budget",
            "tc.tool_modes",
        ]
    );
    assert!(names.iter().all(|name| name.starts_with(RESERVED_PREFIX)));
}

fn exported_set() -> ParameterSet {
    let mut set = ParameterSet::new("support-agent");
    set.declare(&temperature())
        .unwrap()
        .declare(&Parameter::new("prompt.system", "You help.".to_owned()).prompt())
        .unwrap()
        .declare(&Parameter::new(
            "sampling",
            Sampling {
                temperature: 0.2,
                top_p: 1.0,
            },
        ))
        .unwrap()
        .declare(&Parameter::with_schema(
            "tone",
            "short".to_owned(),
            json!({"enum": ["short", "long"]})
                .as_object()
                .unwrap()
                .clone(),
        ))
        .unwrap()
        .declare(&Parameter::new("extra", json!({"any": "shape"})))
        .unwrap();
    set
}

#[test]
fn an_exported_schema_carries_defaults_and_markers() {
    let schema = exported_set().export_schema();

    assert_eq!(schema["$schema"], SCHEMA_DIALECT);
    assert_eq!(schema["title"], "support-agent");
    assert_eq!(schema["type"], "object");
    let properties = schema["properties"].as_object().unwrap();
    assert_eq!(properties.len(), 12);
    assert_eq!(
        properties["temperature"],
        json!({"type": "number", "format": "double", "default": 0.2, "x-call-scoped": true})
    );
    assert_eq!(
        properties["prompt.system"],
        json!({"type": "string", "default": "You help.", "x-prompt": true})
    );
    assert_eq!(
        properties["tone"],
        json!({"enum": ["short", "long"], "default": "short"})
    );
    // A schema of `true` becomes an object so the default can sit in it.
    assert_eq!(properties["extra"], json!({"default": {"any": "shape"}}));
    assert_eq!(
        properties["sampling"]["default"],
        json!({"temperature": 0.2, "top_p": 1.0})
    );
    assert_eq!(properties["tc.endpoints"]["x-call-scoped"], true);
    assert!(properties["tc.region"].get("x-call-scoped").is_none());
    assert!(properties["tc.guards"].get("x-call-scoped").is_none());
}

#[test]
fn an_exported_schema_passes_the_publish_rules_and_validates_its_own_defaults() {
    let schema = exported_set().export_schema();

    // The control plane's publish: the meta-schema, then one validator per parameter, resolving
    // `$ref` against the whole document.
    jsonschema::meta::validate(&schema).unwrap();
    let validators = jsonschema::validator_map_for(&schema).unwrap();
    let properties = schema["properties"].as_object().unwrap();
    for (name, property) in properties {
        let property = property.as_object().unwrap();
        assert!(property.contains_key("default"), "{name}");
        let validator = validators
            .get(&format!("#/properties/{name}"))
            .unwrap_or_else(|| panic!("{name} compiles"));
        assert!(validator.is_valid(&property["default"]), "{name}");
    }
}

#[test]
fn an_exported_schema_refuses_an_override_of_the_wrong_shape() {
    let schema = exported_set().export_schema();
    let validators = jsonschema::validator_map_for(&schema).unwrap();
    let validator = |name: &str| validators.get(&format!("#/properties/{name}")).unwrap();

    assert!(!validator("temperature").is_valid(&json!("hot")));
    assert!(!validator("tone").is_valid(&json!("medium")));
    assert!(!validator("sampling").is_valid(&json!({"temperature": 1.0})));
    assert!(!validator("tc.tool_modes").is_valid(&json!({"search": "sometimes"})));
    assert!(validator("tc.tool_modes").is_valid(&json!({"search": "read_only"})));
    assert!(
        validator("tc.endpoints").is_valid(&json!({"fast": [{"id": "openai-east", "weight": 3}]}))
    );
    assert!(!validator("tc.endpoints").is_valid(&json!({"fast": [{"weight": 3}]})));
}
