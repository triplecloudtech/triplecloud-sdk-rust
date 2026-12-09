//! A bundle payload read into memory, and the resolution of a config for a request.
//!
//! The rule mirrors the control plane's `resolve_config`, except that lookup here never relies
//! on the order of the wire: configs and pins are keyed in maps.

use std::collections::{BTreeMap, btree_map::Entry};

use prost::Message;

use crate::{
    IMPLEMENTED_FEATURE_LEVEL,
    context::RequestContext,
    document::{ConfigDocument, DocumentError},
    evaluation::{ConfigDecision, Decision, TicketExchange},
    ticket::TicketInput,
    wire::{BundlePayload, ConfigOverrides, PinnedOverrides},
};

/// Why a payload was refused. A refused payload yields no snapshot, so a caller keeps the one it
/// had.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// The bytes are not a `BundlePayload`.
    #[error("the bytes are not a bundle payload: {0}")]
    Undecodable(#[from] prost::DecodeError),
    /// The bundle uses features of a higher SDK feature level than this crate implements.
    #[error("the bundle needs SDK feature level {required}, this crate implements {implemented}")]
    FeatureLevelTooHigh {
        /// The lowest feature level that may apply the bundle.
        required: u32,
        /// The feature level this crate implements.
        implemented: u32,
    },
    /// Two configs of the bundle carry the same name.
    #[error("the bundle lists the config {0:?} more than once")]
    DuplicateConfig(String),
    /// Two pins of one config carry the same end user org id.
    #[error("the config {config:?} pins the end user org {end_user_org_id:?} more than once")]
    DuplicatePin {
        /// The name of the config.
        config: String,
        /// The end user org id that is pinned twice.
        end_user_org_id: String,
    },
}

/// The outcome of resolving a config for one request.
#[derive(Debug)]
pub enum Resolution<'a> {
    /// The bundle does not list the config: the environment does not serve it.
    NotInBundle,
    /// The bundle lists the config, but the document the request is served does not parse. Only
    /// requests served that document see this; nothing falls back to another version.
    Invalid(InvalidConfig<'a>),
    /// The config, ready to evaluate.
    Resolved(ResolvedConfig<'a>),
}

/// A config document served to a request, parsed.
#[derive(Debug)]
pub struct ResolvedConfig<'a> {
    version_id: &'a str,
    is_pinned: bool,
    document: &'a ConfigDocument,
}

impl<'a> ResolvedConfig<'a> {
    /// The id of the version served: the live version, or the pinned one.
    pub const fn version_id(&self) -> &'a str {
        self.version_id
    }

    /// Whether the version was served because the request's end user org is pinned to it.
    pub const fn is_pinned(&self) -> bool {
        self.is_pinned
    }

    /// The parsed document of the version served.
    pub const fn document(&self) -> &'a ConfigDocument {
        self.document
    }
}

/// A config document served to a request that the registry's shape rules refuse.
#[derive(Debug)]
pub struct InvalidConfig<'a> {
    version_id: &'a str,
    is_pinned: bool,
    error: &'a DocumentError,
}

impl<'a> InvalidConfig<'a> {
    /// The id of the version served: the live version, or the pinned one.
    pub const fn version_id(&self) -> &'a str {
        self.version_id
    }

    /// Whether the version was served because the request's end user org is pinned to it.
    pub const fn is_pinned(&self) -> bool {
        self.is_pinned
    }

    /// Why the document was refused.
    pub const fn error(&self) -> &'a DocumentError {
        self.error
    }
}

/// One version of a config, live or pinned, parsed once when the snapshot is built.
#[derive(Debug)]
struct ConfigVersion {
    version_id: String,
    document: Result<ConfigDocument, DocumentError>,
}

impl ConfigVersion {
    fn new(version_id: String, document: &[u8]) -> Self {
        Self {
            version_id,
            document: ConfigDocument::parse(document),
        }
    }

    const fn resolve(&self, is_pinned: bool) -> Resolution<'_> {
        match &self.document {
            Ok(document) => Resolution::Resolved(ResolvedConfig {
                version_id: self.version_id.as_str(),
                is_pinned,
                document,
            }),
            Err(error) => Resolution::Invalid(InvalidConfig {
                version_id: self.version_id.as_str(),
                is_pinned,
                error,
            }),
        }
    }
}

/// A config of the bundle: its live version and the versions its end user orgs are pinned to.
#[derive(Debug)]
struct ConfigEntry {
    live: ConfigVersion,
    version_by_org_id: BTreeMap<String, ConfigVersion>,
}

impl ConfigEntry {
    /// `name` is the config's, borrowed only to name it in a [`SnapshotError::DuplicatePin`].
    fn new(
        name: &str,
        version_id: String,
        document: &[u8],
        pins: Vec<PinnedOverrides>,
    ) -> Result<Self, SnapshotError> {
        let mut version_by_org_id = BTreeMap::new();
        for pin in pins {
            match version_by_org_id.entry(pin.end_user_org_id) {
                Entry::Occupied(occupied_entry) => {
                    return Err(SnapshotError::DuplicatePin {
                        config: name.to_owned(),
                        end_user_org_id: occupied_entry.key().clone(),
                    });
                }
                Entry::Vacant(vacant_entry) => {
                    vacant_entry.insert(ConfigVersion::new(pin.version_id, &pin.document));
                }
            }
        }
        Ok(Self {
            live: ConfigVersion::new(version_id, document),
            version_by_org_id,
        })
    }
}

/// The live configs of one environment at one bundle serial, ready to answer requests.
///
/// Every document, live and pinned, is parsed once when the snapshot is built. A snapshot is
/// immutable and does no I/O.
#[derive(Debug)]
pub struct Snapshot {
    workspace_id: String,
    environment: String,
    serial: u64,
    config_by_name: BTreeMap<String, ConfigEntry>,
}

// Callers share one snapshot across tasks: a field that is not `Send + Sync` must fail the build.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Snapshot>();
};

impl Snapshot {
    /// Reads the bytes of a verified `BundlePayload` into a snapshot.
    ///
    /// A document that does not parse does not refuse the snapshot: only the requests served it
    /// get [`Resolution::Invalid`].
    ///
    /// # Errors
    ///
    /// Refuses bytes that are not a payload, a payload whose `min_sdk_feature_level` is above
    /// [`IMPLEMENTED_FEATURE_LEVEL`], and a payload that repeats a config name or, within one
    /// config, an end user org id. Nothing is resolved to "one of" the repeats.
    pub fn from_payload(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let payload = BundlePayload::decode(bytes)?;
        if payload.min_sdk_feature_level > IMPLEMENTED_FEATURE_LEVEL {
            return Err(SnapshotError::FeatureLevelTooHigh {
                required: payload.min_sdk_feature_level,
                implemented: IMPLEMENTED_FEATURE_LEVEL,
            });
        }
        let mut config_by_name = BTreeMap::new();
        for overrides in payload.configs {
            let ConfigOverrides {
                name,
                version_id,
                document,
                pins,
            } = overrides;
            match config_by_name.entry(name) {
                Entry::Occupied(occupied_entry) => {
                    return Err(SnapshotError::DuplicateConfig(occupied_entry.key().clone()));
                }
                Entry::Vacant(vacant_entry) => {
                    let config = ConfigEntry::new(vacant_entry.key(), version_id, &document, pins)?;
                    vacant_entry.insert(config);
                }
            }
        }
        Ok(Self {
            workspace_id: payload.workspace_id,
            environment: payload.environment,
            serial: payload.serial,
            config_by_name,
        })
    }

    /// The workspace the bundle belongs to, as the text the payload carries.
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    /// The slug of the environment the bundle belongs to.
    pub fn environment(&self) -> &str {
        &self.environment
    }

    /// The position of the bundle in its environment.
    pub const fn serial(&self) -> u64 {
        self.serial
    }

    /// Resolves the config `config_name` for a request.
    ///
    /// The name and the org id match byte for byte, case-sensitive. A request whose end user org
    /// id equals a pin of the config is served that pin's version; every other request is served
    /// the live version. `None` and `Some("")` both mean the request has no org id and are served
    /// the live version.
    pub fn resolve(&self, config_name: &str, end_user_org_id: Option<&str>) -> Resolution<'_> {
        let Some(config) = self.config_by_name.get(config_name) else {
            return Resolution::NotInBundle;
        };
        let pin_version = end_user_org_id
            .filter(|org| !org.is_empty())
            .and_then(|org| config.version_by_org_id.get(org));
        pin_version.map_or_else(
            || config.live.resolve(false),
            |version| version.resolve(true),
        )
    }

    /// Evaluates the configs `config_names` for one request.
    ///
    /// Each name is resolved as [`Self::resolve`] does, with the context's end user org id, and
    /// answered in request order, a repeated name each time. A config not in the bundle or served
    /// an invalid document does not stop the others. In a resolved document every study is
    /// evaluated in document order. A study whose layer is taken, by the rule of
    /// [`AssignmentReason::LayerTaken`](crate::evaluation::AssignmentReason::LayerTaken), is
    /// skipped unhashed; otherwise the unit the context offers it is hashed with the bundle's
    /// workspace id, the arm owning the slot assigns the request, and its parameters are laid over
    /// the document's.
    ///
    /// With a `ticket` input and a context that has a session id, the studies of a session-,
    /// end user- or end user org-unit keep what the session ticket holds for them, and the
    /// decision carries the ticket for the session to hold next. A ticket that does not verify,
    /// is bound to another workspace, environment or session, or comes with a context that has no
    /// session id is ignored and reported in [`Decision::is_ticket_rejected`].
    pub fn evaluate<'s>(
        &'s self,
        config_names: &[&str],
        context: &RequestContext<'_>,
        ticket: Option<TicketInput<'_>>,
    ) -> Decision<'s> {
        let mut exchange = TicketExchange::from_input(ticket, self, context.session_id());
        let configs = config_names
            .iter()
            .map(|&name| {
                let resolution = self.resolve(name, context.end_user_org_id());
                let decision = ConfigDecision::new(
                    name,
                    resolution,
                    &self.workspace_id,
                    context,
                    exchange.accepted(),
                );
                exchange.record(&decision);
                decision
            })
            .collect();
        exchange.close(configs)
    }
}

#[cfg(test)]
mod tests {
    use prost::Message;
    use serde_json::json;

    use super::{Resolution, Snapshot, SnapshotError};
    use crate::wire::{BundlePayload, ConfigOverrides, PinnedOverrides};

    const WORKSPACE_ID: &str = "0b6a2e4c-9d1f-4c3e-8a7b-5f2d1e0c9b8a";

    fn payload(configs: Vec<ConfigOverrides>, min_level: u32) -> Vec<u8> {
        BundlePayload {
            serial: 7,
            workspace_id: WORKSPACE_ID.to_owned(),
            environment: "prod".to_owned(),
            configs,
            min_sdk_feature_level: min_level,
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn document(marker: &str) -> Vec<u8> {
        json!({ "parameters": { "marker": marker }, "studies": [] })
            .to_string()
            .into_bytes()
    }

    fn invalid_document() -> Vec<u8> {
        b"not json".to_vec()
    }

    fn config(name: &str, version_id: &str, document: Vec<u8>) -> ConfigOverrides {
        ConfigOverrides {
            name: name.to_owned(),
            version_id: version_id.to_owned(),
            document,
            pins: Vec::new(),
        }
    }

    fn pin(end_user_org_id: &str, version_id: &str, document: Vec<u8>) -> PinnedOverrides {
        PinnedOverrides {
            end_user_org_id: end_user_org_id.to_owned(),
            version_id: version_id.to_owned(),
            document,
        }
    }

    fn with_pins(mut config: ConfigOverrides, pins: Vec<PinnedOverrides>) -> ConfigOverrides {
        config.pins = pins;
        config
    }

    fn snapshot(configs: Vec<ConfigOverrides>) -> Snapshot {
        Snapshot::from_payload(&payload(configs, 0)).expect("the fixture payload is valid")
    }

    #[test]
    fn a_snapshot_keeps_the_bundle_identity() {
        let snapshot = snapshot(Vec::new());

        assert_eq!(snapshot.serial(), 7);
        assert_eq!(snapshot.workspace_id(), WORKSPACE_ID);
        assert_eq!(snapshot.environment(), "prod");
    }

    #[test]
    fn refuses_bytes_that_are_not_a_payload() {
        let result = Snapshot::from_payload(&[0xff, 0xff]);

        assert!(matches!(result, Err(SnapshotError::Undecodable(_))));
    }

    #[test]
    fn refuses_a_payload_above_the_implemented_feature_level() {
        let result = Snapshot::from_payload(&payload(Vec::new(), 2));

        assert!(matches!(
            result,
            Err(SnapshotError::FeatureLevelTooHigh {
                required: 2,
                implemented: 1
            })
        ));
        assert!(Snapshot::from_payload(&payload(Vec::new(), 0)).is_ok());
        assert!(Snapshot::from_payload(&payload(Vec::new(), 1)).is_ok());
    }

    #[test]
    fn refuses_a_repeated_config_name_or_pin() {
        let repeated_config = Snapshot::from_payload(&payload(
            vec![
                config("checkout", "v1", document("a")),
                config("checkout", "v2", document("b")),
            ],
            0,
        ));
        let repeated_pin = Snapshot::from_payload(&payload(
            vec![with_pins(
                config("checkout", "v1", document("a")),
                vec![
                    pin("acme", "v2", document("b")),
                    pin("acme", "v3", document("c")),
                ],
            )],
            0,
        ));

        assert!(matches!(
            repeated_config,
            Err(SnapshotError::DuplicateConfig(name)) if name == "checkout"
        ));
        assert!(matches!(
            repeated_pin,
            Err(SnapshotError::DuplicatePin { config, end_user_org_id })
                if config == "checkout" && end_user_org_id == "acme"
        ));
    }

    #[test]
    fn resolves_regardless_of_wire_order() {
        let snapshot = snapshot(vec![
            with_pins(
                config("zeta", "z-live", document("z")),
                vec![
                    pin("org-b", "z-b", document("zb")),
                    pin("org-a", "z-a", document("za")),
                ],
            ),
            config("alpha", "a-live", document("a")),
        ]);

        assert!(matches!(
            snapshot.resolve("alpha", None),
            Resolution::Resolved(resolved) if resolved.version_id() == "a-live"
        ));
        assert!(matches!(
            snapshot.resolve("zeta", Some("org-a")),
            Resolution::Resolved(resolved) if resolved.version_id() == "z-a"
        ));
        assert!(matches!(
            snapshot.resolve("zeta", Some("org-b")),
            Resolution::Resolved(resolved) if resolved.version_id() == "z-b"
        ));
    }

    #[test]
    fn an_absent_config_is_not_in_the_bundle() {
        let snapshot = snapshot(vec![config("checkout", "v1", document("a"))]);

        assert!(matches!(
            snapshot.resolve("missing", None),
            Resolution::NotInBundle
        ));
        assert!(matches!(
            snapshot.resolve("Checkout", None),
            Resolution::NotInBundle
        ));
    }

    #[test]
    fn a_pinned_org_gets_its_pin_and_everyone_else_the_live_version() {
        let snapshot = snapshot(vec![with_pins(
            config("checkout", "live", document("live")),
            vec![pin("acme", "pinned", document("pinned"))],
        )]);

        let Resolution::Resolved(pinned) = snapshot.resolve("checkout", Some("acme")) else {
            panic!("acme is served its pin");
        };
        assert!(pinned.is_pinned());
        assert_eq!(pinned.version_id(), "pinned");
        assert_eq!(pinned.document().parameters()["marker"].get(), "\"pinned\"");

        // `Some("")` counts as no org id; `ACME` is a different org id byte for byte.
        for org in [Some("other"), None, Some(""), Some("ACME")] {
            let Resolution::Resolved(live) = snapshot.resolve("checkout", org) else {
                panic!("{org:?} is served the live version");
            };
            assert!(!live.is_pinned(), "{org:?}");
            assert_eq!(live.version_id(), "live", "{org:?}");
            assert_eq!(live.document().parameters()["marker"].get(), "\"live\"");
        }
    }

    #[test]
    fn an_empty_org_id_does_not_select_a_pin_listed_under_an_empty_id() {
        let snapshot = snapshot(vec![with_pins(
            config("checkout", "live", document("live")),
            vec![pin("", "pinned", document("pinned"))],
        )]);

        assert!(matches!(
            snapshot.resolve("checkout", Some("")),
            Resolution::Resolved(resolved)
                if resolved.version_id() == "live" && !resolved.is_pinned()
        ));
    }

    #[test]
    fn an_invalid_live_document_does_not_affect_a_pinned_org() {
        let snapshot = snapshot(vec![
            with_pins(
                config("checkout", "live", invalid_document()),
                vec![pin("acme", "pinned", document("pinned"))],
            ),
            config("search", "search-live", document("s")),
        ]);

        assert!(matches!(
            snapshot.resolve("checkout", None),
            Resolution::Invalid(invalid) if invalid.version_id() == "live" && !invalid.is_pinned()
        ));
        assert!(matches!(
            snapshot.resolve("checkout", Some("acme")),
            Resolution::Resolved(resolved)
                if resolved.version_id() == "pinned" && resolved.is_pinned()
        ));
        assert!(matches!(
            snapshot.resolve("search", None),
            Resolution::Resolved(resolved) if resolved.version_id() == "search-live"
        ));
    }

    #[test]
    fn an_invalid_pinned_document_does_not_affect_the_live_version() {
        let snapshot = snapshot(vec![
            with_pins(
                config("checkout", "live", document("live")),
                vec![pin("acme", "pinned", invalid_document())],
            ),
            config("search", "search-live", document("s")),
        ]);

        let Resolution::Invalid(invalid) = snapshot.resolve("checkout", Some("acme")) else {
            panic!("acme is served its invalid pin");
        };
        assert!(invalid.is_pinned());
        assert_eq!(invalid.version_id(), "pinned");
        assert!(matches!(
            invalid.error(),
            crate::document::DocumentError::Shape(_)
        ));
        assert!(matches!(
            snapshot.resolve("checkout", None),
            Resolution::Resolved(resolved)
                if resolved.version_id() == "live" && !resolved.is_pinned()
        ));
        assert!(matches!(
            snapshot.resolve("search", Some("acme")),
            Resolution::Resolved(resolved) if resolved.version_id() == "search-live"
        ));
    }
}
