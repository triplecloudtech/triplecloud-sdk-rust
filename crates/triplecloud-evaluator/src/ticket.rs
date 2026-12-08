//! The session ticket: what a session's frozen studies hold, signed so that any replica sharing the
//! key trusts a ticket another one issued.
//!
//! The byte layout is a contract every SDK port reproduces byte for byte: `test-vectors/README.md`
//! states it, and `test-vectors/evaluate/tickets.json` pins it.

use std::{cmp::Ordering, collections::BTreeMap, fmt};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, de::IntoDeserializer};
use sha2::Sha256;

use crate::document::StudyUnit;

/// What the signed message starts with: the ASCII name of the tag, then a zero byte.
pub const TICKET_TAG_DOMAIN: &[u8] = b"triplecloud.evaluator.v1.ticket\0";

/// The first byte of every ticket payload this crate writes and the only one it reads.
pub const TICKET_FORMAT_VERSION: u8 = 1;

/// The shortest key a ticket may be signed with.
pub const TICKET_KEY_MIN_LENGTH_BYTES: usize = 32;

/// The length of an HMAC-SHA256 tag, which ends every ticket.
const TAG_LENGTH_BYTES: usize = 32;

type TicketMac = Hmac<Sha256>;

/// The secret that signs and verifies session tickets.
#[derive(Clone)]
pub struct TicketKey {
    mac: TicketMac,
}

impl fmt::Debug for TicketKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("TicketKey").finish_non_exhaustive()
    }
}

impl TicketKey {
    /// A key from its bytes.
    ///
    /// # Errors
    ///
    /// Refuses a key shorter than [`TICKET_KEY_MIN_LENGTH_BYTES`].
    pub fn new(key: &[u8]) -> Result<Self, TicketKeyError> {
        if key.len() < TICKET_KEY_MIN_LENGTH_BYTES {
            return Err(TicketKeyError::TooShort {
                length_bytes: key.len(),
            });
        }
        let mac = TicketMac::new_from_slice(key).expect("HMAC takes a key of any length");
        Ok(Self { mac })
    }

    /// The MAC of [`TICKET_TAG_DOMAIN`] followed by `payload`, ready to finalize or verify.
    fn sign(&self, payload: &[u8]) -> TicketMac {
        let mut mac = self.mac.clone();
        mac.update(TICKET_TAG_DOMAIN);
        mac.update(payload);
        mac
    }
}

/// The session ticket side of one evaluation call: the key that verifies and signs tickets, and
/// the ticket the session holds, if it holds one.
#[derive(Debug, Clone, Copy)]
pub struct TicketInput<'a> {
    key: &'a TicketKey,
    ticket: Option<&'a str>,
}

impl<'a> TicketInput<'a> {
    /// The input of a session that holds no ticket yet.
    pub const fn new(key: &'a TicketKey) -> Self {
        Self { key, ticket: None }
    }

    /// Sets the ticket the session holds, as the text a previous decision returned. Every string
    /// given is verified, the empty string included.
    #[must_use]
    pub const fn with_ticket(mut self, ticket: &'a str) -> Self {
        self.ticket = Some(ticket);
        self
    }

    /// The key that verifies and signs tickets.
    pub const fn key(&self) -> &'a TicketKey {
        self.key
    }

    /// The ticket the session holds, if any.
    pub const fn ticket(&self) -> Option<&'a str> {
        self.ticket
    }
}

/// Why bytes were refused as a [`TicketKey`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TicketKeyError {
    /// The key is shorter than [`TICKET_KEY_MIN_LENGTH_BYTES`].
    #[error("a ticket key is {length_bytes} bytes, fewer than {TICKET_KEY_MIN_LENGTH_BYTES}")]
    TooShort {
        /// The length of the key given.
        length_bytes: usize,
    },
}

/// Why a ticket string was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TicketError {
    /// The text is not base64url without padding, in its one canonical form.
    #[error("the ticket is not unpadded base64url")]
    NotBase64,
    /// The bytes are fewer than an HMAC-SHA256 tag.
    #[error("the ticket is shorter than its tag")]
    TooShortForTag,
    /// The tag does not verify with the key: another key signed it, or a byte was changed.
    #[error("the ticket's tag does not verify")]
    TagMismatch,
    /// The payload starts with a format version other than [`TICKET_FORMAT_VERSION`].
    #[error("the ticket has format version {0}")]
    UnsupportedVersion(u8),
    /// The payload ends inside a field.
    #[error("the ticket ends inside a field")]
    Truncated,
    /// A string field is not UTF-8.
    #[error("a ticket string is not UTF-8")]
    NotUtf8,
    /// A unit name is neither empty nor the wire name of a unit.
    #[error("the ticket names the unknown unit {0:?}")]
    UnknownUnit(String),
    /// The byte saying whether an arm follows is neither 0 nor 1.
    #[error("the ticket has the arm flag {0}")]
    InvalidArmFlag(u8),
    /// An entry sorts before the one written ahead of it.
    #[error("the ticket's entries are not sorted")]
    UnsortedEntries,
    /// An entry repeats the config and study of the one written ahead of it.
    #[error("the ticket repeats an entry")]
    RepeatedEntry,
    /// Bytes follow the last entry.
    #[error("the ticket has bytes after its last entry")]
    TrailingBytes,
}

/// What a session holds in one frozen study: the unit hashed and the arm it got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketEntry {
    unit: Option<StudyUnit>,
    arm: Option<String>,
}

impl TicketEntry {
    pub(crate) const fn new(unit: Option<StudyUnit>, arm: Option<String>) -> Self {
        Self { unit, arm }
    }

    /// The unit hashed when the study was first evaluated in the session; `None` when nothing was.
    pub const fn unit(&self) -> Option<StudyUnit> {
        self.unit
    }

    /// The arm the session holds; `None` when it holds none.
    pub fn arm(&self) -> Option<&str> {
        self.arm.as_deref()
    }
}

/// A session ticket: the session it is bound to and, per frozen study, what the session holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTicket {
    workspace_id: String,
    environment: String,
    session_id: String,
    serial: u64,
    entry_by_study_by_config: BTreeMap<String, BTreeMap<String, TicketEntry>>,
}

impl SessionTicket {
    /// A ticket without entries, bound to a session that started at bundle `serial`.
    pub(crate) const fn new(
        workspace_id: String,
        environment: String,
        session_id: String,
        serial: u64,
    ) -> Self {
        Self {
            workspace_id,
            environment,
            session_id,
            serial,
            entry_by_study_by_config: BTreeMap::new(),
        }
    }

    /// The workspace the ticket is bound to.
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    /// The environment the ticket is bound to.
    pub fn environment(&self) -> &str {
        &self.environment
    }

    /// The session the ticket is bound to.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The serial of the bundle that started the session.
    pub const fn serial(&self) -> u64 {
        self.serial
    }

    /// What the session holds in the study `study` of the config `config`.
    pub fn entry(&self, config: &str, study: &str) -> Option<&TicketEntry> {
        self.entry_by_study_by_config.get(config)?.get(study)
    }

    /// Every entry as (config, study, entry), sorted by config name, then study name, byte for
    /// byte.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &str, &TicketEntry)> {
        self.entry_by_study_by_config
            .iter()
            .flat_map(|(config, entry_by_study)| {
                entry_by_study
                    .iter()
                    .map(move |(study, entry)| (config.as_str(), study.as_str(), entry))
            })
    }

    /// Records `entry` for the study `study` of `config`, unless the ticket already holds one.
    pub(crate) fn record(&mut self, config: &str, study: &str, entry: TicketEntry) {
        let entry_by_study = match self.entry_by_study_by_config.get_mut(config) {
            Some(entry_by_study) => entry_by_study,
            None => self
                .entry_by_study_by_config
                .entry(config.to_owned())
                .or_default(),
        };
        if !entry_by_study.contains_key(study) {
            entry_by_study.insert(study.to_owned(), entry);
        }
    }

    /// Records every entry of `other`, as [`Self::record`] does each.
    pub(crate) fn record_all(&mut self, other: Self) {
        for (config, entry_by_study) in other.entry_by_study_by_config {
            let held_entry_by_study = self.entry_by_study_by_config.entry(config).or_default();
            for (study, entry) in entry_by_study {
                held_entry_by_study.entry(study).or_insert(entry);
            }
        }
    }

    /// Whether the ticket holds no entry.
    pub(crate) fn is_empty(&self) -> bool {
        self.entry_by_study_by_config
            .values()
            .all(BTreeMap::is_empty)
    }

    /// Whether the ticket is bound to this workspace, environment and session, byte for byte.
    pub(crate) fn is_bound_to(
        &self,
        workspace_id: &str,
        environment: &str,
        session_id: &str,
    ) -> bool {
        self.workspace_id == workspace_id
            && self.environment == environment
            && self.session_id == session_id
    }

    /// The ticket as text, signed with `key`.
    pub(crate) fn encode(&self, key: &TicketKey) -> String {
        let mut bytes = self.to_payload();
        let tag = key.sign(&bytes).finalize().into_bytes();
        bytes.extend_from_slice(&tag);
        URL_SAFE_NO_PAD.encode(bytes)
    }

    /// The payload's bytes; entries in [`Self::entries`] order, which is the order a reader
    /// requires.
    fn to_payload(&self) -> Vec<u8> {
        let mut payload = vec![TICKET_FORMAT_VERSION];
        for text in [&self.workspace_id, &self.environment, &self.session_id] {
            Self::write_text(&mut payload, text);
        }
        payload.extend_from_slice(&self.serial.to_be_bytes());
        let count: usize = self
            .entry_by_study_by_config
            .values()
            .map(BTreeMap::len)
            .sum();
        let count = u32::try_from(count).expect("a ticket holds fewer than 2^32 entries");
        payload.extend_from_slice(&count.to_be_bytes());
        for (config, study, entry) in self.entries() {
            Self::write_text(&mut payload, config);
            Self::write_text(&mut payload, study);
            Self::write_text(&mut payload, entry.unit.map_or("", StudyUnit::as_str));
            match &entry.arm {
                None => payload.push(0),
                Some(arm) => {
                    payload.push(1);
                    Self::write_text(&mut payload, arm);
                }
            }
        }
        payload
    }

    /// Appends `text` as its UTF-8 byte length, a big-endian `u32`, then its bytes.
    fn write_text(payload: &mut Vec<u8>, text: &str) {
        // Every text here is an id or a name from a context or a document, far below 4 GiB.
        let length = u32::try_from(text.len()).expect("a ticket text is shorter than 4 GiB");
        payload.extend_from_slice(&length.to_be_bytes());
        payload.extend_from_slice(text.as_bytes());
    }

    /// Reads a ticket that `key` signed.
    ///
    /// # Errors
    ///
    /// Refuses, in this order: text that is not base64url without padding, bytes shorter than
    /// the tag, a tag that does not verify, then a payload that breaks the format in any way.
    /// Whether the ticket is bound to the request's session is not checked here.
    pub fn decode(text: &str, key: &TicketKey) -> Result<Self, TicketError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| TicketError::NotBase64)?;
        let payload_length = bytes
            .len()
            .checked_sub(TAG_LENGTH_BYTES)
            .ok_or(TicketError::TooShortForTag)?;
        let (payload, tag) = bytes.split_at(payload_length);
        key.sign(payload)
            .verify_slice(tag)
            .map_err(|_| TicketError::TagMismatch)?;
        PayloadReader { remaining: payload }.read_ticket()
    }
}

/// Reads a verified payload, refusing every break of the format: a version other than
/// [`TICKET_FORMAT_VERSION`], a field cut short, text that is not UTF-8, an unknown unit, an arm
/// flag other than 0 or 1, entries not strictly sorted, and bytes after the last entry.
struct PayloadReader<'a> {
    remaining: &'a [u8],
}

impl<'a> PayloadReader<'a> {
    fn read_ticket(mut self) -> Result<SessionTicket, TicketError> {
        let version = self.read_byte()?;
        if version != TICKET_FORMAT_VERSION {
            return Err(TicketError::UnsupportedVersion(version));
        }
        let mut ticket = SessionTicket::new(
            self.read_text()?.to_owned(),
            self.read_text()?.to_owned(),
            self.read_text()?.to_owned(),
            u64::from_be_bytes(self.read_array()?),
        );
        let count = u32::from_be_bytes(self.read_array()?);
        let mut previous_key: Option<(&str, &str)> = None;
        for _ in 0..count {
            let config = self.read_text()?;
            let study = self.read_text()?;
            let unit = self.read_unit()?;
            let arm = match self.read_byte()? {
                0 => None,
                1 => Some(self.read_text()?.to_owned()),
                flag => return Err(TicketError::InvalidArmFlag(flag)),
            };
            // `&str` orders byte for byte, which is the order the format requires.
            match previous_key.map(|previous| (config, study).cmp(&previous)) {
                None | Some(Ordering::Greater) => {}
                Some(Ordering::Equal) => return Err(TicketError::RepeatedEntry),
                Some(Ordering::Less) => return Err(TicketError::UnsortedEntries),
            }
            previous_key = Some((config, study));
            ticket.record(config, study, TicketEntry::new(unit, arm));
        }
        if self.remaining.is_empty() {
            Ok(ticket)
        } else {
            Err(TicketError::TrailingBytes)
        }
    }

    fn read_bytes(&mut self, length: usize) -> Result<&'a [u8], TicketError> {
        let (bytes, rest) = self
            .remaining
            .split_at_checked(length)
            .ok_or(TicketError::Truncated)?;
        self.remaining = rest;
        Ok(bytes)
    }

    fn read_array<const LENGTH: usize>(&mut self) -> Result<[u8; LENGTH], TicketError> {
        let (bytes, rest) = self
            .remaining
            .split_first_chunk::<LENGTH>()
            .ok_or(TicketError::Truncated)?;
        self.remaining = rest;
        Ok(*bytes)
    }

    fn read_byte(&mut self) -> Result<u8, TicketError> {
        let [byte] = self.read_array()?;
        Ok(byte)
    }

    fn read_text(&mut self) -> Result<&'a str, TicketError> {
        let length = u32::from_be_bytes(self.read_array()?);
        let length = usize::try_from(length).map_err(|_| TicketError::Truncated)?;
        std::str::from_utf8(self.read_bytes(length)?).map_err(|_| TicketError::NotUtf8)
    }

    /// The empty string is no unit; any other text must be a unit's wire name.
    fn read_unit(&mut self) -> Result<Option<StudyUnit>, TicketError> {
        let name = self.read_text()?;
        if name.is_empty() {
            return Ok(None);
        }
        // The wire names are the ones a document's `unit` is read with.
        StudyUnit::deserialize(name.into_deserializer())
            .map(Some)
            .map_err(|_: serde::de::value::Error| TicketError::UnknownUnit(name.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    use super::{
        SessionTicket, TICKET_TAG_DOMAIN, TicketEntry, TicketError, TicketKey, TicketKeyError,
    };
    use crate::document::StudyUnit;

    const WORKSPACE_ID: &str = "0b6a2e4c-9d1f-4c3e-8a7b-5f2d1e0c9b8a";

    fn key_bytes(first: u8) -> Vec<u8> {
        (first..first + 32).collect()
    }

    fn key() -> TicketKey {
        TicketKey::new(&key_bytes(0)).unwrap()
    }

    /// The fixture's entries, recorded out of order. The two non-ASCII study names sort one way by
    /// UTF-8 bytes and the other way by UTF-16 code units.
    fn fixture() -> SessionTicket {
        let mut ticket = SessionTicket::new(
            WORKSPACE_ID.to_owned(),
            "prod".to_owned(),
            "s1".to_owned(),
            7,
        );
        let entries = [
            ("billing", "plan", Some(StudyUnit::Trace), Some("x")),
            (
                "assistant",
                "\u{1d518}",
                Some(StudyUnit::EndUserOrg),
                Some("b"),
            ),
            ("assistant", "tone", None, None),
            ("assistant", "\u{ff71}", Some(StudyUnit::Session), None),
            (
                "assistant",
                "planner",
                Some(StudyUnit::EndUser),
                Some("treatment"),
            ),
        ];
        for (config, study, unit, arm) in entries {
            ticket.record(
                config,
                study,
                TicketEntry::new(unit, arm.map(str::to_owned)),
            );
        }
        ticket
    }

    // Produced by an independent Python implementation (`hmac`, `hashlib`, `base64`) with the key
    // 0x00..=0x1f.
    const FIXTURE_TICKET: &str = "AQAAACQwYjZhMmU0Yy05ZDFmLTRjM2UtOGE3Yi01ZjJkMWUwYzliOGEAAAAEcHJvZAAAA\
        AJzMQAAAAAAAAAHAAAABQAAAAlhc3Npc3RhbnQAAAAHcGxhbm5lcgAAAAhlbmRfdXNlcgEAAAAJdHJlYXRtZW50AAAAC\
        WFzc2lzdGFudAAAAAR0b25lAAAAAAAAAAAJYXNzaXN0YW50AAAAA--9sQAAAAdzZXNzaW9uAAAAAAlhc3Npc3RhbnQAA\
        AAE8J2UmAAAAAxlbmRfdXNlcl9vcmcBAAAAAWIAAAAHYmlsbGluZwAAAARwbGFuAAAABXRyYWNlAQAAAAF44II97zvUp\
        ZZxGoiC6F_PfCuHxmyCqUgW6CEFG-_6tbs";
    // The same implementation: workspace "ws", environment "prod", session "s1", the largest
    // serial, no entries.
    const EMPTY_TICKET: &str =
        "AQAAAAJ3cwAAAARwcm9kAAAAAnMx__________8AAAAAgolQ7loR8fWEIvnXkk_2BawTpfWaF7oo6rSvtzWjMJU";

    #[test]
    fn encoding_matches_the_independent_implementation() {
        let empty = SessionTicket::new(
            "ws".to_owned(),
            "prod".to_owned(),
            "s1".to_owned(),
            u64::MAX,
        );

        assert_eq!(fixture().encode(&key()), FIXTURE_TICKET);
        assert_eq!(empty.encode(&key()), EMPTY_TICKET);
    }

    #[test]
    fn a_decoded_ticket_equals_the_one_encoded() {
        let ticket = fixture();

        let decoded = SessionTicket::decode(&ticket.encode(&key()), &key()).unwrap();

        assert_eq!(decoded, ticket);
        assert_eq!(
            (
                decoded.workspace_id(),
                decoded.environment(),
                decoded.session_id(),
                decoded.serial()
            ),
            (WORKSPACE_ID, "prod", "s1", 7)
        );
        let entries: Vec<(&str, &str, Option<StudyUnit>, Option<&str>)> = decoded
            .entries()
            .map(|(config, study, entry)| (config, study, entry.unit(), entry.arm()))
            .collect();
        assert_eq!(
            entries,
            vec![
                (
                    "assistant",
                    "planner",
                    Some(StudyUnit::EndUser),
                    Some("treatment")
                ),
                ("assistant", "tone", None, None),
                ("assistant", "\u{ff71}", Some(StudyUnit::Session), None),
                (
                    "assistant",
                    "\u{1d518}",
                    Some(StudyUnit::EndUserOrg),
                    Some("b")
                ),
                ("billing", "plan", Some(StudyUnit::Trace), Some("x")),
            ]
        );
        assert_eq!(
            decoded.entry("billing", "plan").map(TicketEntry::arm),
            Some(Some("x"))
        );
        assert_eq!(decoded.entry("billing", "tone"), None);
        assert_eq!(decoded.entry("missing", "plan"), None);
    }

    #[test]
    fn recording_keeps_an_entry_already_held() {
        let mut ticket = fixture();

        ticket.record(
            "assistant",
            "planner",
            TicketEntry::new(Some(StudyUnit::Session), None),
        );

        assert_eq!(ticket, fixture());
    }

    #[test]
    fn a_key_shorter_than_32_bytes_is_refused() {
        assert_eq!(
            TicketKey::new(&key_bytes(0)[..31]).unwrap_err(),
            TicketKeyError::TooShort { length_bytes: 31 }
        );
        assert_eq!(
            TicketKey::new(&[]).unwrap_err(),
            TicketKeyError::TooShort { length_bytes: 0 }
        );
        assert!(TicketKey::new(&key_bytes(0)).is_ok());
        assert!(TicketKey::new(&(0..33).collect::<Vec<u8>>()).is_ok());
    }

    #[test]
    fn a_key_does_not_show_its_bytes() {
        assert_eq!(format!("{:?}", key()), "TicketKey { .. }");
    }

    /// `payload` with its tag, signed apart from the crate's encoder, as ticket text.
    fn sign(payload: &[u8], key_first_byte: u8) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&key_bytes(key_first_byte)).unwrap();
        mac.update(TICKET_TAG_DOMAIN);
        mac.update(payload);
        let mut bytes = payload.to_vec();
        bytes.extend_from_slice(&mac.finalize().into_bytes());
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn text(value: &str) -> Vec<u8> {
        let mut bytes = u32::try_from(value.len()).unwrap().to_be_bytes().to_vec();
        bytes.extend_from_slice(value.as_bytes());
        bytes
    }

    /// A payload of version `version` bound to the fixture's session, with `count` and the
    /// entries' bytes as given.
    fn payload(version: u8, count: u32, entries: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = vec![version];
        for field in [WORKSPACE_ID, "prod", "s1"] {
            bytes.extend(text(field));
        }
        bytes.extend(7_u64.to_be_bytes());
        bytes.extend(count.to_be_bytes());
        for entry in entries {
            bytes.extend(entry);
        }
        bytes
    }

    /// An entry's bytes; `arm` is the flag byte and, for flag 1, the arm name.
    fn entry(config: &str, study: &str, unit: &str, arm: (u8, Option<&str>)) -> Vec<u8> {
        let mut bytes = [text(config), text(study), text(unit)].concat();
        bytes.push(arm.0);
        if let Some(name) = arm.1 {
            bytes.extend(text(name));
        }
        bytes
    }

    fn decode_error(ticket: &str) -> TicketError {
        SessionTicket::decode(ticket, &key()).unwrap_err()
    }

    #[test]
    fn rejects_text_that_is_not_canonical_unpadded_base64url() {
        let padded = format!("{EMPTY_TICKET}=");
        let standard_alphabet = EMPTY_TICKET.replace('_', "/");
        // The last character carries bits past the end of the bytes; setting one is non-canonical.
        let mut non_canonical = FIXTURE_TICKET.to_owned();
        non_canonical.pop();
        non_canonical.push('t');
        for ticket in [
            "!!!!",
            "not a ticket",
            &padded,
            &standard_alphabet,
            &non_canonical,
            "AAAAA",
        ] {
            assert_eq!(decode_error(ticket), TicketError::NotBase64, "{ticket:?}");
        }
    }

    #[test]
    fn rejects_bytes_shorter_than_the_tag() {
        assert_eq!(decode_error(""), TicketError::TooShortForTag);
        assert_eq!(
            decode_error(&URL_SAFE_NO_PAD.encode([0_u8; 31])),
            TicketError::TooShortForTag
        );
        // Exactly a tag: the empty payload verifies and then lacks its version byte.
        assert_eq!(decode_error(&sign(&[], 0)), TicketError::Truncated);
        assert_eq!(
            decode_error(&URL_SAFE_NO_PAD.encode([0_u8; 32])),
            TicketError::TagMismatch
        );
    }

    #[test]
    fn rejects_a_changed_byte_a_truncated_ticket_and_another_key() {
        let bytes = URL_SAFE_NO_PAD.decode(FIXTURE_TICKET).unwrap();
        let tampered = |index: usize| {
            let mut changed = bytes.clone();
            changed[index] ^= 0x01;
            URL_SAFE_NO_PAD.encode(changed)
        };
        let cases = [
            ("first payload byte", tampered(0)),
            ("a byte of the environment", tampered(48)),
            ("last tag byte", tampered(bytes.len() - 1)),
            (
                "last byte dropped",
                URL_SAFE_NO_PAD.encode(&bytes[..bytes.len() - 1]),
            ),
            (
                "tag dropped",
                URL_SAFE_NO_PAD.encode(&bytes[..bytes.len() - 32]),
            ),
            ("signed with another key", sign(&payload(1, 0, &[]), 1)),
        ];
        for (case, ticket) in cases {
            assert_eq!(decode_error(&ticket), TicketError::TagMismatch, "{case}");
        }
    }

    #[test]
    fn rejects_a_signed_payload_that_breaks_the_format() {
        let planner = entry("assistant", "planner", "end_user", (1, Some("treatment")));
        let tone = entry("assistant", "tone", "", (0, None));
        let mut trailing = payload(1, 1, std::slice::from_ref(&planner));
        trailing.push(0);
        let mut not_utf8 = payload(1, 0, &[]);
        not_utf8[5] = 0xff;
        let cases = [
            (
                "a byte after the last entry",
                trailing,
                TicketError::TrailingBytes,
            ),
            (
                "version 2",
                payload(2, 0, &[]),
                TicketError::UnsupportedVersion(2),
            ),
            (
                "version 0",
                payload(0, 0, &[]),
                TicketError::UnsupportedVersion(0),
            ),
            (
                "entries out of order",
                payload(1, 2, &[tone, planner.clone()]),
                TicketError::UnsortedEntries,
            ),
            (
                "an entry repeated",
                payload(1, 2, &[planner.clone(), planner.clone()]),
                TicketError::RepeatedEntry,
            ),
            (
                "UTF-16 order instead of byte order",
                payload(
                    1,
                    2,
                    &[
                        entry("assistant", "\u{1d518}", "", (0, None)),
                        entry("assistant", "\u{ff71}", "", (0, None)),
                    ],
                ),
                TicketError::UnsortedEntries,
            ),
            (
                "arm flag 2",
                payload(
                    1,
                    1,
                    &[entry("assistant", "planner", "end_user", (2, None))],
                ),
                TicketError::InvalidArmFlag(2),
            ),
            (
                "an unknown unit",
                payload(1, 1, &[entry("assistant", "planner", "user", (0, None))]),
                TicketError::UnknownUnit("user".to_owned()),
            ),
            (
                "a unit name in another case",
                payload(
                    1,
                    1,
                    &[entry("assistant", "planner", "End_User", (0, None))],
                ),
                TicketError::UnknownUnit("End_User".to_owned()),
            ),
            (
                "fewer entries than counted",
                payload(1, 2, std::slice::from_ref(&planner)),
                TicketError::Truncated,
            ),
            (
                "a length past the end",
                payload(1, 1, &[text("assistant")[..6].to_vec()]),
                TicketError::Truncated,
            ),
            ("bytes that are not UTF-8", not_utf8, TicketError::NotUtf8),
        ];
        for (case, bytes, expected) in cases {
            assert_eq!(decode_error(&sign(&bytes, 0)), expected, "{case}");
        }
        let in_byte_order = payload(
            1,
            3,
            &[
                planner,
                entry("assistant", "\u{ff71}", "", (0, None)),
                entry("assistant", "\u{1d518}", "", (0, None)),
            ],
        );
        assert!(SessionTicket::decode(&sign(&in_byte_order, 0), &key()).is_ok());
    }

    #[test]
    fn a_ticket_is_bound_to_its_workspace_environment_and_session() {
        let ticket = fixture();

        assert!(ticket.is_bound_to(WORKSPACE_ID, "prod", "s1"));
        for (workspace_id, environment, session_id) in [
            ("ws-other", "prod", "s1"),
            (WORKSPACE_ID, "staging", "s1"),
            (WORKSPACE_ID, "prod", "s2"),
            (WORKSPACE_ID, "prod", "S1"),
        ] {
            assert!(
                !ticket.is_bound_to(workspace_id, environment, session_id),
                "{workspace_id} {environment} {session_id}"
            );
        }
    }
}
