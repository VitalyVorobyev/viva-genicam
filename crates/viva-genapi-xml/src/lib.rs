#![cfg_attr(docsrs, feature(doc_cfg))]
//! Load and pre-parse GenICam XML using quick-xml.
//!
//! This crate provides types and functions for parsing GenICam XML descriptions
//! into a structured representation that can be used by the core evaluation engine.

#[cfg(feature = "fetch")]
mod archive;
mod builders;
#[cfg(feature = "fetch")]
mod fetch;
mod parsers;
mod util;

#[cfg(feature = "fetch")]
pub use fetch::{fetch_and_load_xml, fetch_raw_xml};

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use quick_xml::name::QName;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use parsers::{
    missing_command_value, parse_boolean, parse_category, parse_category_empty, parse_command,
    parse_converter, parse_enum, parse_float, parse_int_converter, parse_integer, parse_port,
    parse_port_empty, parse_register, parse_string, parse_struct_reg, parse_swissknife,
};
use util::{attribute_value, skip_element};

/// Source of the numeric value backing an enumeration entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnumValueSrc {
    /// Numeric literal declared directly in the XML.
    Literal(i64),
    /// Value obtained from another node referenced via `<pValue>`.
    FromNode(String),
}

/// Where a `<Command>` takes the value it writes.
///
/// GenICam Standard v2.1.1 §2.8.8: the command value "is written into a node
/// which is referenced to by a pValue element", and it "can alternatively also
/// be taken from pCommandValue". One of the two is required — the standard's
/// table of defaults (§3.2) gives none — so a `<Command>` declaring neither is
/// skipped rather than given an invented value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandValueSrc {
    /// `<CommandValue>`: a constant.
    Literal(i64),
    /// `<pCommandValue>`: the node whose value is written, read each time the
    /// command executes. Hikrobot's `UserSetSave` takes the selected user
    /// set's index this way.
    FromNode(String),
}

/// One value of an indexed `<Integer>` or `<Float>`: a constant, or the
/// value of another node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IndexedSrc<T> {
    /// `<ValueIndexed>` or `<ValueDefault>`: a constant.
    Literal(T),
    /// `<pValueIndexed>` or `<pValueDefault>`: the node whose value it is.
    FromNode(String),
}

/// A `<ValueIndexed Index="…">` or `<pValueIndexed Index="…">`: the value an
/// indexed node holds while its index reads `index`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct IndexedEntry<T> {
    /// The `Index` attribute.
    pub index: i64,
    /// The value for that index.
    pub value: IndexedSrc<T>,
}

/// An `<Integer>` or `<Float>` that picks its value from a table by the value
/// of an index node (GenICam Standard v2.1.1 §2.8.5, §2.8.9):
///
/// ```xml
/// <Integer Name="d_90">
///     <pIndex>d_88</pIndex>
///     <pValueIndexed Index="3">d_257</pValueIndexed>
///     <pValueDefault>d_1049</pValueDefault>
/// </Integer>
/// ```
///
/// The entry whose index the `<pIndex>` node reads is the value; an index no
/// entry names takes the default. On such a node `<pIndex>` is not an address
/// term: reading it as one is how a Basler a2A4096-44g5m's `TriggerMode`
/// read the GigE Vision bootstrap register at 3 × 4 (issue #210).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct IndexedValue<T> {
    /// `<pIndex>`: the node whose value selects the entry.
    pub index: String,
    /// The entries, in document order.
    pub entries: Vec<IndexedEntry<T>>,
    /// `<ValueDefault>` or `<pValueDefault>`: the value for an index no entry
    /// names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<IndexedSrc<T>>,
}

impl<T> IndexedSrc<T> {
    /// The node a `<pValueIndexed>` or `<pValueDefault>` names; `None` for a
    /// constant.
    pub fn node(&self) -> Option<&str> {
        match self {
            IndexedSrc::Literal(_) => None,
            IndexedSrc::FromNode(node) => Some(node),
        }
    }
}

impl<T> IndexedValue<T> {
    /// The nodes an entry or the default reads, each once, in document order.
    pub fn value_nodes(&self) -> Vec<&str> {
        let mut nodes: Vec<&str> = Vec::new();
        let values = self.entries.iter().map(|entry| &entry.value);
        for value in values.chain(self.default.as_ref()) {
            if let IndexedSrc::FromNode(node) = value
                && !nodes.contains(&node.as_str())
            {
                nodes.push(node);
            }
        }
        nodes
    }

    /// Every node the value depends on: the index node, then
    /// [`IndexedValue::value_nodes`].
    pub fn referenced_nodes(&self) -> Vec<&str> {
        let mut nodes = vec![self.index.as_str()];
        nodes.extend(self.value_nodes());
        nodes
    }
}

/// References to predicate provider nodes used for runtime gating.
///
/// GenICam's `pIsImplemented`, `pIsAvailable` and `pIsLocked` each point at
/// another node (typically an Integer, Boolean or IntSwissKnife) whose current
/// value gates whether a feature is implemented, accessible, or writable.
/// These three references are shared by most node variants, so we collect them
/// into one struct to keep the variant fields small.
///
/// All three fields are optional; a node with no predicates has
/// [`PredicateRefs::default()`]. Serde fields use the GenICam XML spelling so
/// round-trip JSON matches the XML attribute names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PredicateRefs {
    /// Name of a node evaluating to non-zero iff the feature is implemented.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "pIsImplemented"
    )]
    pub p_is_implemented: Option<String>,
    /// Name of a node evaluating to non-zero iff the feature is accessible now.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "pIsAvailable"
    )]
    pub p_is_available: Option<String>,
    /// Name of a node evaluating to non-zero iff the feature is locked (RW→RO).
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "pIsLocked")]
    pub p_is_locked: Option<String>,
}

impl PredicateRefs {
    /// Iterate over all referenced node names (for dependency-graph walks).
    pub fn references(&self) -> impl Iterator<Item = &str> {
        [
            self.p_is_implemented.as_deref(),
            self.p_is_available.as_deref(),
            self.p_is_locked.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    /// `true` when every field is `None`.
    pub fn is_empty(&self) -> bool {
        self.p_is_implemented.is_none()
            && self.p_is_available.is_none()
            && self.p_is_locked.is_none()
    }
}

/// Declaration for a single enumeration entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EnumEntryDecl {
    /// Symbolic entry name exposed to clients.
    pub name: String,
    /// Source describing how to resolve the numeric value for this entry.
    pub value: EnumValueSrc,
    /// Optional user facing label.
    pub display_name: Option<String>,
    /// Predicate refs controlling whether this entry is implemented / available.
    #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
    pub predicates: PredicateRefs,
    /// `<IsSelfClearing>Yes</IsSelfClearing>`: the device leaves this entry by
    /// itself. GenICam Standard v2.1.1 §2.8.10: an enumeration's
    /// `<PollingTime>` polls only while its value is such an entry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_self_clearing: bool,
}

/// The error a source is carried as when its type is not part of this crate's
/// API: the XML reader's, a number parser's, a transport's.
type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Why a GenICam XML document could not be read or fetched.
///
/// Every variant names where the problem is and carries the error that caused
/// it, if any, as its [`source`](std::error::Error::source) — never flattened
/// into text (ADR-0030).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum XmlError {
    /// The document is not well-formed XML. The source is the XML reader's
    /// own error.
    #[error("malformed XML: {0}")]
    Malformed(#[source] BoxError),
    /// A number in the document does not parse as one.
    #[error("{text:?} is not {expected}: {source}")]
    Number {
        /// The text as written.
        text: String,
        /// What was expected, such as `"an integer"`.
        expected: &'static str,
        /// The number parser's error.
        #[source]
        source: BoxError,
    },
    /// A node or element lacks something the GenICam schema requires of it.
    #[error("{node} is missing {what}")]
    Missing {
        /// The node's name, or the element's tag when it has no name yet.
        node: String,
        /// What is missing, such as `"<Length>"` or `"attribute Name"`.
        what: &'static str,
    },
    /// A node or element is declared in a way the GenICam schema does not
    /// allow.
    #[error("{node} {problem}")]
    Invalid {
        /// The node's name, or the element's tag when it has no name.
        node: String,
        /// What is wrong, such as `"has a zero bit mask"`.
        problem: &'static str,
    },
    /// A node uses an element this crate does not implement yet, such as
    /// `<pLength>`. The node is skipped; the rest of the document loads.
    #[error("{node} declares <{element}>{text}</{element}>, which is not supported yet")]
    Unsupported {
        /// The node.
        node: String,
        /// The element's tag, such as `"pLength"`.
        element: &'static str,
        /// The element's text as written: for a `<pLength>`, the node the
        /// length would be read from.
        text: String,
    },
    /// The document's ZIP archive cannot be read. The source is the archive
    /// reader's error.
    #[error("XML ZIP archive: {0}")]
    Archive(#[source] BoxError),
    /// The document's ZIP archive holds no file, or one larger than `limit`
    /// bytes.
    #[error("XML ZIP archive is empty or exceeds {limit} bytes")]
    ArchiveSize {
        /// The largest document accepted, in bytes.
        limit: u64,
    },
    /// The document is not UTF-8.
    #[error("the XML document is not UTF-8: {0}")]
    Encoding(#[from] std::string::FromUtf8Error),
    /// The device's URL register names no document, or one this crate cannot
    /// read: an HTTP or file URL, or a malformed `local:` one.
    #[error("XML URL {url:?} {problem}")]
    Url {
        /// The URL as the register holds it; empty when the register is.
        url: String,
        /// Why it cannot be followed, such as `"is not supported"`.
        problem: &'static str,
    },
    /// Reading the document from the device failed. The source is the
    /// transport's error.
    #[error("reading the XML from the device: {0}")]
    Transport(#[source] BoxError),
}

impl XmlError {
    /// A transport failure reading the document; `err` becomes the source.
    pub fn transport(err: impl Into<BoxError>) -> Self {
        XmlError::Transport(err.into())
    }

    pub(crate) fn malformed(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        XmlError::Malformed(Box::new(err))
    }

    pub(crate) fn missing(node: impl AsRef<str>, what: &'static str) -> Self {
        XmlError::Missing {
            node: node.as_ref().to_string(),
            what,
        }
    }

    pub(crate) fn invalid(node: impl AsRef<str>, problem: &'static str) -> Self {
        XmlError::Invalid {
            node: node.as_ref().to_string(),
            problem,
        }
    }

    pub(crate) fn number(
        text: &str,
        expected: &'static str,
        err: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        XmlError::Number {
            text: text.to_string(),
            expected,
            source: Box::new(err),
        }
    }
}

/// Visibility level controlling which users see a feature.
///
/// GenICam defines four levels; features at a given level are visible to
/// users at that level and above.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[non_exhaustive]
pub enum Visibility {
    /// Shown to all users (default).
    #[default]
    Beginner,
    /// Shown to experienced users.
    Expert,
    /// Shown only to advanced integrators.
    Guru,
    /// Hidden from all UI presentations.
    Invisible,
}

impl Visibility {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "Beginner" => Some(Self::Beginner),
            "Expert" => Some(Self::Expert),
            "Guru" => Some(Self::Guru),
            "Invisible" => Some(Self::Invisible),
            _ => None,
        }
    }
}

/// Recommended UI representation for a numeric feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Representation {
    /// A linear slider.
    Linear,
    /// A logarithmic slider.
    Logarithmic,
    /// A check box.
    Boolean,
    /// A plain number, no slider.
    PureNumber,
    /// A hexadecimal number.
    HexNumber,
    /// Display as dotted-quad IPv4 address.
    IPV4Address,
    /// Display as colon-separated MAC address.
    MACAddress,
}

impl Representation {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "Linear" => Some(Self::Linear),
            "Logarithmic" => Some(Self::Logarithmic),
            "Boolean" => Some(Self::Boolean),
            "PureNumber" => Some(Self::PureNumber),
            "HexNumber" => Some(Self::HexNumber),
            "IPV4Address" => Some(Self::IPV4Address),
            "MACAddress" => Some(Self::MACAddress),
            _ => None,
        }
    }
}

/// Shared metadata present on every GenICam node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NodeMeta {
    /// Visibility level (Beginner, Expert, Guru, Invisible).
    pub visibility: Visibility,
    /// Long-form description of the feature.
    pub description: Option<String>,
    /// Short tooltip text for UI hover hints.
    pub tooltip: Option<String>,
    /// Human-readable label (may differ from the node name).
    pub display_name: Option<String>,
    /// Recommended UI representation for numeric features.
    pub representation: Option<Representation>,
    /// `<ImposedAccessMode>`: a ceiling on the node's access, whatever its
    /// `<AccessMode>` or `<pValue>` allows. `RW` imposes nothing.
    #[serde(default)]
    pub imposed_access: Option<AccessMode>,
    /// `<Streamable>Yes</Streamable>`: the feature belongs in a saved
    /// configuration. GenICam Standard v2.1.1 §2.8.1: Streamable "denotes that
    /// the corresponding feature is prepared to be stored to and loaded from a
    /// file via the GenApi node tree"; absent means `No` (§3.2).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streamable: bool,
    /// `<Cachable>` as the XML declares it; `None` when it declares none.
    ///
    /// GenICam Standard v2.1.1 §2.8.3 puts it on a register. Absent, the
    /// standard's default depends on the element — `WriteAround` for a
    /// `<FloatReg>`, `WriteThrough` for the other registers (§3.2) — so it is
    /// resolved where the node's kind is known, in `viva-genapi`. A
    /// `<StructEntry>` without its own takes its `<StructReg>`'s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cachable: Option<CachingMode>,
    /// `<PollingTime>`, in milliseconds: "a recommended time interval [in ms]
    /// after which a node should be invalidated" (§2.8.3), a hint. A register
    /// declares it, and so may a `<Command>` (§2.8.8) or an `<Enumeration>`
    /// (§2.8.10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polling_time_ms: Option<u64>,
    /// `<pValueCopy>` targets, in declaration order: nodes that receive every
    /// value written to this one (an `<Integer>`, `<Float>`, `<Enumeration>`
    /// or `<Boolean>`). GenICam Standard v2.1.1 §2.8.5: "SetValue writes to
    /// the pValue and the pValueCopy sub-nodes in the order in which they are
    /// given".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub value_copies: Vec<String>,
    /// How many of [`value_copies`](Self::value_copies), from the first, the
    /// document gives before the node's `<pValue>`: those are written before
    /// it, the others after. Zero without a `<pValue>`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub copies_before_value: usize,
    /// Child elements the parser read past without interpreting them, by
    /// tag, in document order: `<Extension>`, `<DocuURL>`, or something that
    /// changes the value and is not supported yet. A child of an
    /// enumeration's entry is written `EnumEntry/<tag>`; a `<StructReg>`'s
    /// own are its entries', as everything else it declares is.
    /// [`XmlModel::ignored`] lists them for a whole document.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// `<Cachable>`: whether a register's value may be answered from a cache.
///
/// GenICam Standard v2.1.1 §2.8.3: "WriteThrough means that a value written to
/// the camera is written to the cache as well. WriteAround means that only read
/// values are written to the cache" — for a value the camera may change on
/// writing, such as a gain it rounds. With `NoCache`, every read goes to the
/// device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CachingMode {
    /// Never answered from a cache.
    NoCache,
    /// A write caches the written value.
    WriteThrough,
    /// A write leaves nothing cached; the next read asks the device.
    WriteAround,
}

impl CachingMode {
    /// The more restrictive of two modes: `NoCache` over `WriteAround` over
    /// `WriteThrough`. A value read through several registers may be cached
    /// only as far as each of them allows; the GenApi reference
    /// implementation's `Combine` computes the same.
    pub fn combine(self, other: CachingMode) -> CachingMode {
        use CachingMode::{NoCache, WriteAround, WriteThrough};
        match (self, other) {
            (NoCache, _) | (_, NoCache) => NoCache,
            (WriteAround, _) | (_, WriteAround) => WriteAround,
            (WriteThrough, WriteThrough) => WriteThrough,
        }
    }

    /// Parse a `<Cachable>` value. The standard's own example writes `No`;
    /// it, and any value the standard does not define, read as `NoCache`: the
    /// reading that never answers with a stale value.
    pub(crate) fn parse(value: &str) -> Self {
        match value.trim() {
            "WriteThrough" => CachingMode::WriteThrough,
            "WriteAround" => CachingMode::WriteAround,
            "NoCache" | "No" => CachingMode::NoCache,
            other => {
                tracing::warn!(
                    cachable = other,
                    "unknown <Cachable> value, assuming NoCache"
                );
                CachingMode::NoCache
            }
        }
    }
}

/// Access privileges for a GenICam node as described in the XML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessMode {
    /// Read-only node. The underlying register must not be modified by the client.
    RO,
    /// Write-only node. Reading the register is not permitted.
    WO,
    /// Read-write node. The register may be read and written by the client.
    RW,
}

impl AccessMode {
    /// This access under the ceiling an `<ImposedAccessMode>` sets: `RO`
    /// removes writing, `WO` reading, `RW` or no ceiling nothing. `None` when
    /// nothing is left — an `RO` node imposed `WO`.
    pub fn capped_by(self, ceiling: Option<AccessMode>) -> Option<AccessMode> {
        match (self, ceiling) {
            (access, None | Some(AccessMode::RW)) => Some(access),
            (AccessMode::WO, Some(AccessMode::RO)) | (AccessMode::RO, Some(AccessMode::WO)) => None,
            (_, Some(ceiling)) => Some(ceiling),
        }
    }

    /// Parse an `<AccessMode>` value.
    ///
    /// Beyond the three spellings the standard defines, the single-letter forms
    /// `R` / `W` are accepted: they appear in third-party GenICam documents
    /// (including the standard's own conformance fixtures). An unrecognized
    /// value is logged and read as `RO`: a register whose access we cannot
    /// read is not written (backlog GA-26), and one odd register still does
    /// not make a whole camera unusable.
    pub(crate) fn parse(value: &str) -> Result<Self, XmlError> {
        let trimmed = value.trim();
        match trimmed.to_ascii_uppercase().as_str() {
            "RO" | "R" => Ok(AccessMode::RO),
            "WO" | "W" => Ok(AccessMode::WO),
            "RW" | "WR" => Ok(AccessMode::RW),
            other => {
                tracing::warn!(
                    access_mode = other,
                    "unknown <AccessMode> value, assuming RO"
                );
                Ok(AccessMode::RO)
            }
        }
    }
}

/// Register addressing metadata for a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Addressing {
    /// Register address is the **sum** of every declared address term.
    ///
    /// This is the GenICam register address model: `<Address>`, `<pAddress>`
    /// and `<pIndex>` may each appear any number of times on one register and
    /// all of them add up. A node such as
    ///
    /// ```xml
    /// <IntReg Name="SerialPortSource_Val">
    ///   <pAddress>SerialPortSourceAddr</pAddress>
    ///   <Address>0x00000008</Address>
    /// </IntReg>
    /// ```
    ///
    /// lives eight bytes past the block base, not at the base and not at
    /// offset eight. Keeping only one term reads the wrong register and says
    /// nothing about it — that was issue #35.
    Sum {
        /// Terms to add together, in declaration order.
        terms: Vec<AddressTerm>,
        /// Length of the register block in bytes.
        len: u32,
        /// `<pPort>`: the port the address is relative to, verbatim; `None`
        /// when the element is absent, which means the device.
        ///
        /// A chunk port's addresses count from the start of one chunk in a
        /// stream buffer, an event port's from the start of one event — not
        /// from anywhere in the device's memory (GenICam Standard v2.1.1
        /// §2.8.16). [`XmlModel::ports`] says which port is which.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<String>,
        /// `<pLength>`: the node the length is read from at runtime, in
        /// place of `len` — "alternatively the length can be read from another
        /// node" (GenICam Standard v2.1.1 §2.8.3). `len` is then `0`, unless
        /// the document declares a `<Length>` as well. A bare `<pIndex>`
        /// strides by the length read.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p_length: Option<String>,
    },
}

/// One contribution to a register address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AddressTerm {
    /// `<Address>` — a literal offset.
    ///
    /// Signed: GenICam Standard v2.1.1 §2.8.16 lets a register on a chunk port
    /// declare a negative address, "interpreted as offset from the back of the
    /// chunk". Baumer's HXG20 reads `ChunkImageLength` at `-4`. A hex literal
    /// keeps its bit pattern, so `0xFFFFFFFFFFFFFFFC` is `-4` too.
    Fixed(i64),
    /// `<pAddress>` — an offset read from another node at runtime.
    Node(String),
    /// `<pIndex>` — an index read from another node, scaled by a stride.
    Index {
        /// Node supplying the index.
        node: String,
        /// Stride each index step advances the address by.
        offset: IndexOffset,
    },
}

/// Stride applied to a `<pIndex>` value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexOffset {
    /// `<pIndex Offset="64">` — a literal stride.
    Fixed(u64),
    /// `<pIndex pOffset="Node">` — a stride read from another node.
    Node(String),
    /// `<pIndex>` with neither attribute: the stride is the register length.
    Length,
}

impl Addressing {
    /// A plain device register at a literal address.
    pub fn fixed(address: i64, len: u32) -> Self {
        Addressing::Sum {
            terms: vec![AddressTerm::Fixed(address)],
            len,
            port: None,
            p_length: None,
        }
    }

    /// Register block length in bytes, as declared by `<Length>`; `0` for a
    /// register whose length is read from [`Addressing::length_node`].
    pub fn byte_len(&self) -> u32 {
        match self {
            Addressing::Sum { len, .. } => *len,
        }
    }

    /// The `<pLength>` node the length is read from at runtime, if any.
    pub fn length_node(&self) -> Option<&str> {
        match self {
            Addressing::Sum { p_length, .. } => p_length.as_deref(),
        }
    }

    /// The `<pPort>` the address is relative to; `None` means the device.
    pub fn port(&self) -> Option<&str> {
        match self {
            Addressing::Sum { port, .. } => port.as_deref(),
        }
    }

    /// Names of every node this addressing reads at resolution time.
    ///
    /// Used to build the invalidation graph: when one of these changes, the
    /// address changes, so anything cached against it is stale.
    pub fn referenced_nodes(&self) -> Vec<&str> {
        match self {
            Addressing::Sum {
                terms, p_length, ..
            } => terms
                .iter()
                .flat_map(|term| match term {
                    AddressTerm::Fixed(_) => Vec::new(),
                    AddressTerm::Node(node) => vec![node.as_str()],
                    AddressTerm::Index { node, offset } => match offset {
                        IndexOffset::Node(stride) => vec![node.as_str(), stride.as_str()],
                        _ => vec![node.as_str()],
                    },
                })
                .chain(p_length.as_deref())
                .collect(),
        }
    }
}

/// Whether a register's bits are interpreted as a signed or unsigned integer.
///
/// GenICam's default is `Unsigned`; `<Sign>Signed</Sign>` opts in. Getting
/// this wrong is invisible until a register's top bit is set — a
/// `GevCurrentIPAddress` of 192.168.1.160 then reads as a large negative
/// number, and a mask comparison such as `(CTRL | 0xFDFFFFFF) = 0xFFFFFFFF`
/// can never be true.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sign {
    /// `<Sign>Unsigned</Sign>`, and the default when `<Sign>` is absent.
    #[default]
    Unsigned,
    /// `<Sign>Signed</Sign>`: the payload is two's complement.
    Signed,
}

impl Sign {
    pub(crate) fn parse(tag: &str) -> Option<Self> {
        match tag.trim().to_ascii_lowercase().as_str() {
            "signed" => Some(Sign::Signed),
            "unsigned" => Some(Sign::Unsigned),
            _ => None,
        }
    }

    /// Whether values should be sign-extended.
    pub fn is_signed(self) -> bool {
        matches!(self, Sign::Signed)
    }
}

/// Byte order used to interpret a multi-byte register payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ByteOrder {
    /// The first byte contains the least significant bits.
    Little,
    /// The first byte contains the most significant bits.
    Big,
}

impl ByteOrder {
    pub(crate) fn parse(tag: &str) -> Option<Self> {
        match tag.trim().to_ascii_lowercase().as_str() {
            "littleendian" => Some(ByteOrder::Little),
            "bigendian" => Some(ByteOrder::Big),
            _ => None,
        }
    }
}

fn default_big_endian() -> ByteOrder {
    ByteOrder::Big
}

/// Bitfield metadata describing a sub-range of a register payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BitField {
    /// Starting bit offset within the interpreted register value.
    pub bit_offset: u16,
    /// Number of bits covered by the field.
    pub bit_length: u16,
    /// Byte order used when interpreting the enclosing register.
    pub byte_order: ByteOrder,
}

/// Byte-level encoding of the payload behind a `<Float>` / `<FloatReg>` node.
///
/// GenICam's XSD lets a float feature be backed by either:
///
/// - a native IEEE 754 register — a `<FloatReg>` element, or a `<Float>` whose
///   addressing reads exactly 4 or 8 bytes and carries no `<Scale>`/`<Offset>`;
/// - a scaled integer register — a `<Float>` that declares `<Scale>` and/or
///   `<Offset>` and reads the register bytes as a signed integer.
///
/// Prior to this field, `get_float`/`set_float` always used the scaled-integer
/// codec. That returned the bit pattern of the IEEE 754 value decoded as i64
/// for fields such as `AcquisitionFrameRate` (e.g. `1106247680` for 30.0) —
/// see `doc/2026-04-12-genapi-numeric-type-dispatch.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FloatEncoding {
    /// Register bytes are an IEEE 754 value (4 bytes → f32, 8 bytes → f64).
    Ieee754,
    /// Register bytes are a signed integer; `Scale` and `Offset` map to the
    /// user-facing value.
    #[default]
    ScaledInteger,
}

/// Output type of a SwissKnife expression node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SkOutput {
    /// Integer output. The runtime rounds the computed value to the nearest
    /// integer with ties going towards zero.
    Integer,
    /// Floating point output. The runtime exposes the value as a `f64` without
    /// any additional processing.
    #[default]
    Float,
}

impl SkOutput {
    pub(crate) fn parse(tag: &str) -> Option<Self> {
        match tag.trim().to_ascii_lowercase().as_str() {
            "integer" => Some(SkOutput::Integer),
            "float" => Some(SkOutput::Float),
            _ => None,
        }
    }
}
/// How a converter's `<FormulaFrom>` moves with its raw value.
///
/// GenICam Standard v2.1.1 §2.8.13: `<Slope>` "indicates if the formula is
/// monotonously Increasing or Decreasing, if it is Varying (in this case the
/// full number range is used), or if the slope is determined in an Automatic
/// way by probing the function". It decides how the raw node's minimum and
/// maximum map onto the converter's: a decreasing formula turns the raw
/// maximum into the feature's minimum. §3.2 makes `Automatic` the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Slope {
    /// The feature value grows with the raw value.
    Increasing,
    /// The feature value falls as the raw value grows.
    Decreasing,
    /// Neither: the converter's range is the full number range.
    Varying,
    /// Found by evaluating the formula at the raw bounds.
    #[default]
    Automatic,
}

impl Slope {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "Increasing" => Some(Slope::Increasing),
            "Decreasing" => Some(Slope::Decreasing),
            "Varying" => Some(Slope::Varying),
            "Automatic" => Some(Slope::Automatic),
            _ => None,
        }
    }
}

/// Named literals and sub-formulas declared alongside a formula.
///
/// GenApi lets a `<SwissKnife>`, `<IntSwissKnife>` or `<Converter>` name parts
/// of its own formula:
///
/// ```xml
/// <Constant Name="TEN">10</Constant>
/// <Expression Name="XPLUS2">TEN + X</Expression>
/// <Formula>TEN * XPLUS2</Formula>
/// ```
///
/// Both are resolved by substitution when the runtime builds the node, so the
/// evaluator never sees them. Declaration order matters: an `<Expression>` may
/// refer to constants and to expressions declared before it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FormulaBindings {
    /// `<Constant Name="..">literal</Constant>` pairs, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constants: Vec<(String, String)>,
    /// `<Expression Name="..">formula</Expression>` pairs, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expressions: Vec<(String, String)>,
}

impl FormulaBindings {
    /// Whether nothing was declared.
    pub fn is_empty(&self) -> bool {
        self.constants.is_empty() && self.expressions.is_empty()
    }
}

/// Declaration of a SwissKnife node consisting of an arithmetic expression.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SwissKnifeDecl {
    /// Feature name exposed to clients.
    pub name: String,
    /// Shared metadata.
    pub meta: NodeMeta,
    /// Raw expression string to be parsed by the runtime.
    pub expr: String,
    /// Mapping of variables used in the expression to provider node names.
    pub variables: Vec<(String, String)>,
    /// Desired output type (integer or float).
    pub output: SkOutput,
    /// Named literals and sub-formulas referenced by `expr`.
    #[serde(default, skip_serializing_if = "FormulaBindings::is_empty")]
    pub bindings: FormulaBindings,
    /// Predicate refs gating implementation / availability.
    #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
    pub predicates: PredicateRefs,
}

/// Declaration of a Converter node for bidirectional value transformation.
///
/// Converters expose a floating-point value computed from an underlying
/// register or node via a formula.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConverterDecl {
    /// Feature name exposed to clients.
    pub name: String,
    /// Shared metadata.
    pub meta: NodeMeta,
    /// Name of the node providing the raw register value.
    pub p_value: String,
    /// `<FormulaTo>`: converts the feature value to the raw register value.
    /// This is the *write* direction; its `FROM` variable is the incoming
    /// value.
    pub formula_to: String,
    /// `<FormulaFrom>`: converts the raw register value to the feature value.
    /// This is the *read* direction; its `TO` variable is the raw value.
    pub formula_from: String,
    /// Mapping of formula variables to provider node names for `formula_to`.
    pub variables_to: Vec<(String, String)>,
    /// Mapping of formula variables to provider node names for `formula_from`.
    pub variables_from: Vec<(String, String)>,
    /// Named literals and sub-formulas referenced by either formula.
    #[serde(default, skip_serializing_if = "FormulaBindings::is_empty")]
    pub bindings: FormulaBindings,
    /// Engineering unit (if provided).
    pub unit: Option<String>,
    /// Desired output type.
    pub output: SkOutput,
    /// `<Slope>`: how the feature value moves with the raw one.
    #[serde(default)]
    pub slope: Slope,
    /// Predicate refs gating implementation / availability / lock state.
    #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
    pub predicates: PredicateRefs,
}

/// Declaration of an IntConverter node for integer-specific bidirectional conversion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct IntConverterDecl {
    /// Feature name exposed to clients.
    pub name: String,
    /// Shared metadata.
    pub meta: NodeMeta,
    /// Name of the node providing the raw register value.
    pub p_value: String,
    /// `<FormulaTo>`: converts the feature value to the raw register value.
    /// This is the *write* direction; its `FROM` variable is the incoming
    /// value.
    pub formula_to: String,
    /// `<FormulaFrom>`: converts the raw register value to the feature value.
    /// This is the *read* direction; its `TO` variable is the raw value.
    pub formula_from: String,
    /// Mapping of formula variables to provider node names for `formula_to`.
    pub variables_to: Vec<(String, String)>,
    /// Mapping of formula variables to provider node names for `formula_from`.
    pub variables_from: Vec<(String, String)>,
    /// Named literals and sub-formulas referenced by either formula.
    #[serde(default, skip_serializing_if = "FormulaBindings::is_empty")]
    pub bindings: FormulaBindings,
    /// Engineering unit (if provided).
    pub unit: Option<String>,
    /// `<Slope>`: how the feature value moves with the raw one.
    #[serde(default)]
    pub slope: Slope,
    /// Predicate refs gating implementation / availability / lock state.
    #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
    pub predicates: PredicateRefs,
}

/// Declaration of a string feature: a `<StringReg>`, which reads a register,
/// or a `<String>`, which holds a `<Value>` or takes its value from the node
/// `<pValue>` names (GenICam Standard v2.1.1 §2.8.11 and §2.8.12).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StringDecl {
    /// Feature name exposed to clients.
    pub name: String,
    /// Shared metadata.
    pub meta: NodeMeta,
    /// The register a `<StringReg>` reads; `None` for a `<String>`.
    pub addressing: Option<Addressing>,
    /// `<pValue>`: the node a `<String>` reads and writes its value through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pvalue: Option<String>,
    /// `<Value>`: the start value of a `<String>` that has no `<pValue>`, a
    /// floating node holding whatever is written to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Access privileges: a `<StringReg>`'s `<AccessMode>`, read-only when it
    /// declares none. A `<String>` declares none: a floating one is `RW`, and
    /// one with a `<pValue>` is as writable as the node it names.
    pub access: AccessMode,
    /// Predicate refs gating implementation / availability / lock state.
    #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
    pub predicates: PredicateRefs,
    /// GenICam `<pInvalidator>` references, in declaration order: each names a
    /// node whose change makes this node's cached value stale.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalidators: Vec<String>,
}

/// Declaration of a `<Register>` node — raw byte-array register access.
///
/// The base register type: an address, a byte count, and no interpretation of
/// the bytes at all. `<StringReg>` is this plus UTF-8/NUL decoding.
///
/// The length lives in [`Addressing`] rather than in a field here, because a
/// bare `<pIndex>` strides by the register's length and address resolution
/// already reads it from there — a `<Length>`, or the node a `<pLength>`
/// names ([`Addressing::length_node`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RegisterDecl {
    /// Feature name exposed to clients.
    pub name: String,
    /// Shared metadata.
    pub meta: NodeMeta,
    /// Addressing metadata for the register block, including its byte length.
    pub addressing: Addressing,
    /// Access privileges. An absent `<AccessMode>` means read-only.
    pub access: AccessMode,
    /// Predicate refs gating implementation / availability / lock state.
    #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
    pub predicates: PredicateRefs,
    /// GenICam `<pInvalidator>` references, in declaration order: each names a
    /// node whose change makes this node's cached value stale.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invalidators: Vec<String>,
}

/// Declaration of a node extracted from the GenICam XML description.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum NodeDecl {
    /// Integer feature backed by a register block or delegated via pValue.
    Integer {
        /// Feature name.
        name: String,
        /// Shared metadata (visibility, description, tooltip, etc.).
        meta: NodeMeta,
        /// Addressing metadata (absent when delegated via `pvalue`).
        addressing: Option<Addressing>,
        /// Length in bytes of the register payload; `0` when a `<pLength>`
        /// node gives it ([`Addressing::length_node`]).
        len: u32,
        /// Access privileges.
        access: AccessMode,
        /// `<Min>`; `None` when the XML declares none.
        ///
        /// Absent is not the same as `i64::MIN`: a document may declare the
        /// full domain, and a feature delegating through `<pValue>` takes the
        /// bound of the node it delegates to when it declares none itself.
        min: Option<i64>,
        /// `<Max>`; `None` when the XML declares none.
        max: Option<i64>,
        /// `<Inc>`; `None` when the XML declares none (GenICam's default
        /// increment is 1).
        inc: Option<i64>,
        /// Engineering unit (if provided).
        unit: Option<String>,
        /// Optional bitfield metadata describing the active bit range.
        bitfield: Option<BitField>,
        /// Whether the register payload is signed. Defaults to unsigned.
        #[serde(default)]
        sign: Sign,
        /// Byte order of the register payload. Defaults to [`ByteOrder::Big`]
        /// (the GenICam default). Recorded here as well as on `bitfield`,
        /// because an unmasked register has no bitfield to carry it.
        #[serde(default = "default_big_endian")]
        byte_order: ByteOrder,
        /// `<pSelected>`: the features this node selects.
        ///
        /// GenICam Standard v2.1.1 §2.8.4 puts `<pSelected>` on the
        /// *selector*, naming each feature that "will show a different value
        /// depending on the value of selector node".
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        selected: Vec<String>,
        /// Node providing the value (delegates read/write to another node).
        pvalue: Option<String>,
        /// Node providing the dynamic maximum.
        p_max: Option<String>,
        /// Node providing the dynamic minimum.
        p_min: Option<String>,
        /// Node providing the dynamic increment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p_inc: Option<String>,
        /// Static value (for constant integer nodes with `<Value>`).
        value: Option<i64>,
        /// `<pIndex>` with `<ValueIndexed>`/`<pValueIndexed>` and
        /// `<ValueDefault>`/`<pValueDefault>`: a value picked from a table.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        indexed: Option<IndexedValue<i64>>,
        /// Predicate refs gating implementation / availability / lock state.
        #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
        predicates: PredicateRefs,
        /// GenICam `<pInvalidator>` references, in declaration order: each names a
        /// node whose change makes this node's cached value stale.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        invalidators: Vec<String>,
    },
    /// Floating point feature backed by an integer register with scaling,
    /// a native IEEE 754 register, or delegated via pValue.
    Float {
        /// The feature's name.
        name: String,
        /// Shared metadata: visibility, description, tooltip.
        meta: NodeMeta,
        /// Addressing metadata (absent when delegated via `pvalue`).
        addressing: Option<Addressing>,
        /// Declared access mode.
        access: AccessMode,
        /// `<Min>`; `None` when the XML declares none.
        min: Option<f64>,
        /// `<Max>`; `None` when the XML declares none.
        max: Option<f64>,
        /// `<Unit>`, such as `"us"`.
        unit: Option<String>,
        /// Optional rational scale applied to the raw register value.
        scale: Option<(i64, i64)>,
        /// Optional additive offset applied after scaling.
        offset: Option<f64>,
        /// Node providing the value (delegates read/write to another node).
        pvalue: Option<String>,
        /// Node providing the dynamic minimum.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p_min: Option<String>,
        /// Node providing the dynamic maximum.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p_max: Option<String>,
        /// `<Inc>`; `None` when the XML declares none. Reported, not verified
        /// on writing (GenICam Standard v2.1.1 §2.8.9).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inc: Option<f64>,
        /// Node providing the dynamic increment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p_inc: Option<String>,
        /// `<Value>`: the start value of a floating `<Float>`, one with no
        /// register and no `<pValue>` (GenICam Standard v2.1.1 §2.8.9).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<f64>,
        /// `<pIndex>` with `<ValueIndexed>`/`<pValueIndexed>` and
        /// `<ValueDefault>`/`<pValueDefault>`: a value picked from a table.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        indexed: Option<IndexedValue<f64>>,
        /// How the register payload should be interpreted — native IEEE 754
        /// or scaled integer. Defaults to [`FloatEncoding::ScaledInteger`] to
        /// preserve existing behaviour for XML that relied on it.
        #[serde(default)]
        encoding: FloatEncoding,
        /// Byte order of the register payload. Defaults to [`ByteOrder::Big`]
        /// (the GenICam default).
        #[serde(default = "default_big_endian")]
        byte_order: ByteOrder,
        /// Predicate refs gating implementation / availability / lock state.
        #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
        predicates: PredicateRefs,
        /// GenICam `<pInvalidator>` references, in declaration order: each names a
        /// node whose change makes this node's cached value stale.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        invalidators: Vec<String>,
    },
    /// Enumeration feature exposing a list of named integer values.
    Enum {
        /// The feature's name.
        name: String,
        /// Shared metadata: visibility, description, tooltip.
        meta: NodeMeta,
        /// Addressing metadata (absent when delegated via `pvalue`).
        addressing: Option<Addressing>,
        /// Declared access mode.
        access: AccessMode,
        /// The entries, in document order.
        entries: Vec<EnumEntryDecl>,
        /// The entry selected when nothing else says.
        default: Option<String>,
        /// `<pSelected>`: the features this enumeration selects (GenICam
        /// Standard v2.1.1 §2.8.4).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        selected: Vec<String>,
        /// Node providing the integer value (delegates register read/write).
        pvalue: Option<String>,
        /// `<Value>`: the start value of an enumeration with no register
        /// behind it, a selector the host keeps (AVT's `GainSelector`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<i64>,
        /// Predicate refs gating implementation / availability / lock state.
        #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
        predicates: PredicateRefs,
    },
    /// Boolean feature backed by a single bit/byte register or delegated via pValue.
    Boolean {
        /// The feature's name.
        name: String,
        /// Shared metadata: visibility, description, tooltip.
        meta: NodeMeta,
        /// Addressing metadata (absent when delegated via `pvalue`).
        addressing: Option<Addressing>,
        /// Register length in bytes.
        len: u32,
        /// Declared access mode.
        access: AccessMode,
        /// The bit holding the value, when the register has more.
        bitfield: Option<BitField>,
        /// Node providing the value (delegates read/write to another node).
        pvalue: Option<String>,
        /// On value for pValue-backed booleans.
        on_value: Option<i64>,
        /// Off value for pValue-backed booleans.
        off_value: Option<i64>,
        /// `<Value>`: the start value of a boolean with no register behind
        /// it, compared with `on_value`. AVT and Prosilica declare
        /// `TLParamsLocked` this way.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<i64>,
        /// Predicate refs gating implementation / availability / lock state.
        #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
        predicates: PredicateRefs,
    },
    /// Command feature that triggers an action when written.
    Command {
        /// The feature's name.
        name: String,
        /// Shared metadata: visibility, description, tooltip.
        meta: NodeMeta,
        /// Fixed register address (absent when delegated via `pvalue`).
        address: Option<u64>,
        /// Register length in bytes.
        len: u32,
        /// Node providing the command register (delegates write).
        pvalue: Option<String>,
        /// The value executing the command writes: `<CommandValue>` or
        /// `<pCommandValue>`.
        command_value: CommandValueSrc,
        /// Predicate refs gating implementation / availability / lock state.
        #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
        predicates: PredicateRefs,
    },
    /// Category used to organise features.
    Category {
        /// The category's name.
        name: String,
        /// Shared metadata: visibility, description, tooltip.
        meta: NodeMeta,
        /// The features and categories it contains, in document order.
        children: Vec<String>,
        /// Predicate refs gating implementation / availability.
        #[serde(default, skip_serializing_if = "PredicateRefs::is_empty")]
        predicates: PredicateRefs,
    },
    /// Computed value backed by an arithmetic expression referencing other nodes.
    SwissKnife(SwissKnifeDecl),
    /// Converter transforming raw values to/from user-facing floating-point values.
    Converter(ConverterDecl),
    /// IntConverter transforming raw values to/from user-facing integer values.
    IntConverter(IntConverterDecl),
    /// StringReg for string-typed register access.
    String(StringDecl),
    /// Raw byte-array register access.
    Register(RegisterDecl),
}

impl NodeDecl {
    /// Feature name declared by this node.
    pub fn name(&self) -> &str {
        match self {
            NodeDecl::Integer { name, .. }
            | NodeDecl::Float { name, .. }
            | NodeDecl::Enum { name, .. }
            | NodeDecl::Boolean { name, .. }
            | NodeDecl::Command { name, .. }
            | NodeDecl::Category { name, .. } => name,
            NodeDecl::SwissKnife(decl) => &decl.name,
            NodeDecl::Converter(decl) => &decl.name,
            NodeDecl::IntConverter(decl) => &decl.name,
            NodeDecl::String(decl) => &decl.name,
            NodeDecl::Register(decl) => &decl.name,
        }
    }

    /// The metadata every node kind carries.
    pub fn meta(&self) -> &NodeMeta {
        match self {
            NodeDecl::Integer { meta, .. }
            | NodeDecl::Float { meta, .. }
            | NodeDecl::Enum { meta, .. }
            | NodeDecl::Boolean { meta, .. }
            | NodeDecl::Command { meta, .. }
            | NodeDecl::Category { meta, .. } => meta,
            NodeDecl::SwissKnife(decl) => &decl.meta,
            NodeDecl::Converter(decl) => &decl.meta,
            NodeDecl::IntConverter(decl) => &decl.meta,
            NodeDecl::String(decl) => &decl.meta,
            NodeDecl::Register(decl) => &decl.meta,
        }
    }

    /// Node kind, matching the variant name.
    ///
    /// This is the declaration kind rather than the originating XML tag: an
    /// `<IntReg>` and a `<MaskedIntReg>` both report `Integer`. Useful for
    /// grouping and for reporting nodes that were dropped downstream of
    /// parsing.
    pub fn kind(&self) -> &'static str {
        match self {
            NodeDecl::Integer { .. } => "Integer",
            NodeDecl::Float { .. } => "Float",
            NodeDecl::Enum { .. } => "Enum",
            NodeDecl::Boolean { .. } => "Boolean",
            NodeDecl::Command { .. } => "Command",
            NodeDecl::Category { .. } => "Category",
            NodeDecl::SwissKnife(_) => "SwissKnife",
            NodeDecl::Converter(_) => "Converter",
            NodeDecl::IntConverter(_) => "IntConverter",
            NodeDecl::String(_) => "String",
            NodeDecl::Register(_) => "Register",
        }
    }
}

/// A node element that could not be parsed and was left out of the model.
///
/// Parsing isolates each node, so a declaration we cannot make sense of costs
/// that one feature instead of the whole document. These records exist so the
/// loss is visible rather than silent — surface them in a UI, log them, or
/// assert on them in tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SkippedNode {
    /// XML tag of the node element, e.g. `Integer`.
    pub tag: String,
    /// `Name` attribute, when the element had one.
    pub name: Option<String>,
    /// Rendered parse error explaining why the node was dropped.
    pub error: String,
}

impl SkippedNode {
    /// A node dropped from the document: its tag, its name when it had one,
    /// and why.
    pub fn new(tag: impl Into<String>, name: Option<String>, error: impl Into<String>) -> Self {
        Self {
            tag: tag.into(),
            name,
            error: error.into(),
        }
    }
}

/// A child element of a node that the parser read past without interpreting
/// it: the node loaded, but whatever the element says was not taken into
/// account.
///
/// Most such elements are documentation or presentation — `<Extension>`, a
/// vendor's own block — but not all: a `<String>`'s `<pValue>` was read past
/// this way, so the string read empty and nothing said why (found on an
/// mvBlueFOX3-2004G). These records make that class of loss visible, as
/// [`SkippedNode`] does for whole nodes. See [`XmlModel::ignored`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub struct IgnoredElement {
    /// The node's name.
    pub node: String,
    /// The node's kind, as [`NodeDecl::kind`] names it, or `Port`.
    pub kind: String,
    /// The element's tag, as [`NodeMeta::ignored`] writes it.
    pub element: String,
}

impl IgnoredElement {
    /// An element of `node`, a node of `kind`, read past.
    pub fn new(
        node: impl Into<String>,
        kind: impl Into<String>,
        element: impl Into<String>,
    ) -> Self {
        Self {
            node: node.into(),
            kind: kind.into(),
            element: element.into(),
        }
    }
}

/// What a `<Port>` gives access to.
///
/// GenICam Standard v2.1.1 §2.8.16: a port "is just a proxy that forwards Read
/// and Write calls to the transport layer". One with a `<ChunkID>` "does not
/// give access to a real device, but rather to the chunk of data residing in
/// memory"; one with an `<EventID>` likewise to the data an event message
/// carries. The ids are hexadecimal numbers written without a `0x`: FLIR's
/// `TimestampPort` is `<ChunkID>0508000E</ChunkID>`, its
/// `EventExposureEndPort` `<EventID>9C43</EventID>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PortKind {
    /// The device's own register space.
    Device,
    /// One chunk of a stream buffer, found by its chunk ID.
    Chunk {
        /// `<ChunkID>`.
        chunk_id: u64,
    },
    /// One event message, found by its event ID.
    Event {
        /// `<EventID>`.
        event_id: u64,
    },
}

/// A `<Port>` declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PortDecl {
    /// Port name, as `<pPort>` elements refer to it.
    pub name: String,
    /// What the port reads.
    pub kind: PortKind,
    /// Child elements read past without interpretation, as
    /// [`NodeMeta::ignored`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
}

/// Which camera a document describes, and which revision of the document it
/// is: the `<RegisterDescription>` attributes of GenICam Standard v2.1.1 §2.7.
///
/// "The camera described is identified by the VendorName / ModelName pair";
/// `MajorVersion.MinorVersion.SubMinorVersion` is the version of the XML file
/// itself, distinct from the schema version in [`XmlModel::version`]. Empty
/// strings where the document leaves an attribute out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DocumentIdentity {
    /// `VendorName`.
    pub vendor_name: String,
    /// `ModelName`.
    pub model_name: String,
    /// `MajorVersion.MinorVersion.SubMinorVersion`, or empty when the
    /// document declares none of the three.
    pub version: String,
}

impl DocumentIdentity {
    /// The identity of a document by vendor, model and version.
    pub fn new(
        vendor_name: impl Into<String>,
        model_name: impl Into<String>,
        version: impl Into<String>,
    ) -> Self {
        Self {
            vendor_name: vendor_name.into(),
            model_name: model_name.into(),
            version: version.into(),
        }
    }
}

/// Full XML model describing the GenICam schema version and all declared nodes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct XmlModel {
    /// Combined schema version extracted from the RegisterDescription attributes.
    pub version: String,
    /// The camera the document describes, and the document's own version.
    #[serde(default)]
    pub identity: DocumentIdentity,
    /// Flat list of node declarations present in the document.
    pub nodes: Vec<NodeDecl>,
    /// The `<Port>` declarations, in document order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortDecl>,
    /// Node elements that failed to parse and were skipped. Empty for a clean
    /// document.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedNode>,
}

impl XmlModel {
    /// Every child element the parser read past without interpreting it,
    /// node by node in document order, then the ports'. Empty when the
    /// parser understood every element of every node it kept; see
    /// [`IgnoredElement`].
    pub fn ignored(&self) -> Vec<IgnoredElement> {
        let nodes = self.nodes.iter().flat_map(|node| {
            node.meta()
                .ignored
                .iter()
                .map(|element| IgnoredElement::new(node.name(), node.kind(), element.as_str()))
        });
        let ports = self.ports.iter().flat_map(|port| {
            port.ignored
                .iter()
                .map(|element| IgnoredElement::new(port.name.as_str(), "Port", element.as_str()))
        });
        nodes.chain(ports).collect()
    }
}

/// Minimal metadata extracted from a quick XML scan.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MinimalXmlInfo {
    /// `SchemaMajorVersion.SchemaMinorVersion.SchemaSubMinorVersion`, when declared.
    pub schema_version: Option<String>,
    /// The features the root category lists.
    pub top_level_features: Vec<String>,
}

/// Drop a leading UTF-8 byte-order mark.
///
/// A BOM is valid UTF-8 (`U+FEFF`), so it survives `String::from_utf8` and
/// reaches the parser intact; The Imaging Source's DMK 33GP2000e ships one
/// (issue #122). quick-xml removes it from its own view of the input but does
/// **not** advance `Reader::buffer_position`, so every offset it reports is
/// three bytes short of the true offset into `xml`. [`parse`] slices node
/// elements out of `xml` by those offsets, so each slice lost its closing `>`
/// and every node in the document was skipped. Stripping here keeps quick-xml's
/// positions and our `&str` talking about the same bytes.
fn strip_bom(xml: &str) -> &str {
    xml.strip_prefix('\u{feff}').unwrap_or(xml)
}

/// Parse a GenICam XML snippet and collect minimal metadata.
pub fn parse_into_minimal_nodes(xml: &str) -> Result<MinimalXmlInfo, XmlError> {
    let xml = strip_bom(xml);
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    // Vendor XML is not ours to fix: a lone `&` in a tooltip must not stop us
    // from reading the document.
    reader.config_mut().allow_dangling_amp = true;
    let mut buf = Vec::new();
    let mut depth = 0usize;
    let mut schema_version: Option<String> = None;
    let mut top_level_features = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                handle_start(&e, depth, &mut schema_version, &mut top_level_features)?;
            }
            Ok(Event::Empty(e)) => {
                depth += 1;
                handle_start(&e, depth, &mut schema_version, &mut top_level_features)?;
                depth = depth.saturating_sub(1);
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(XmlError::malformed(err)),
            _ => {}
        }
        buf.clear();
    }

    Ok(MinimalXmlInfo {
        schema_version,
        top_level_features,
    })
}

/// `true` for tags this parser turns into one or more [`NodeDecl`]s.
fn is_node_tag(tag: &str) -> bool {
    matches!(
        tag,
        "Integer"
            | "IntReg"
            | "MaskedIntReg"
            | "IntSwissKnife"
            | "SwissKnife"
            | "Float"
            | "FloatReg"
            | "Enumeration"
            | "Boolean"
            | "Command"
            | "Category"
            | "Converter"
            | "IntConverter"
            | "Register"
            | "StringReg"
            | "String"
            | "StructReg"
    )
}

/// Record an element this parser has no node type for, or `None` if it is not
/// a node at all.
///
/// A node declaration is told from a structural element by its `Name`
/// attribute, which the GenApi schema requires on every node and on nothing
/// else at this level. Without this, an unlisted tag fell through to
/// `skip_element` and vanished — no log line, no [`XmlModel::skipped`] entry,
/// nothing for a corpus test to trip over. `<Register>`, 56 declarations
/// across 14 corpus documents, disappeared exactly this way.
fn unknown_node(tag: &str, start: &BytesStart<'_>) -> Result<Option<SkippedNode>, XmlError> {
    let Some(name) = attribute_value(start, "Name")? else {
        return Ok(None);
    };
    let tag = tag.to_owned();
    tracing::warn!(
        tag = %tag,
        node = %name,
        "skipping node of an unsupported type"
    );
    Ok(Some(SkippedNode {
        error: format!("unsupported node type <{tag}>"),
        tag,
        name: Some(name),
    }))
}

/// Dispatch a node element to its parser. `start` must be the element's start
/// event and `reader` must be positioned just after it.
fn parse_node(
    reader: &mut Reader<&[u8]>,
    start: BytesStart<'_>,
) -> Result<Vec<NodeDecl>, XmlError> {
    let tag = start.name().as_ref().to_string();
    let node = match tag.as_str() {
        "Integer" | "IntReg" | "MaskedIntReg" => parse_integer(reader, start)?,
        "IntSwissKnife" | "SwissKnife" => parse_swissknife(reader, start)?,
        "Float" | "FloatReg" => parse_float(reader, start)?,
        "Enumeration" => parse_enum(reader, start)?,
        "Boolean" => parse_boolean(reader, start)?,
        "Command" => parse_command(reader, start)?,
        "Category" => parse_category(reader, start)?,
        "Converter" => parse_converter(reader, start)?,
        "IntConverter" => parse_int_converter(reader, start)?,
        "Register" => parse_register(reader, start)?,
        "StringReg" | "String" => parse_string(reader, start)?,
        "StructReg" => return parse_struct_reg(reader, start),
        other => {
            return Err(XmlError::invalid(other, "is not a node element"));
        }
    };
    Ok(vec![node])
}

/// Parse one node element in isolation, from a slice spanning the whole element.
///
/// A fresh reader over just this element means a parse failure cannot leave the
/// document-level reader at an unknown position — the caller has already
/// consumed exactly this element and is correctly positioned either way.
fn parse_isolated_node(element: &str) -> Result<Vec<NodeDecl>, XmlError> {
    let mut reader = Reader::from_str(element);
    reader.config_mut().trim_text(true);
    reader.config_mut().allow_dangling_amp = true;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let start = e.into_owned();
                let mut nodes = parse_node(&mut reader, start)?;
                nodes.extend(parsers::embedded_knives(element)?);
                return Ok(nodes);
            }
            Ok(Event::Eof) => {
                return Err(XmlError::invalid("node element", "is empty"));
            }
            Err(err) => return Err(XmlError::malformed(err)),
            // Leading whitespace or a comment before the start tag.
            _ => {}
        }
    }
}

/// Parse one `<Port>` element in isolation, as [`parse_isolated_node`] does
/// for a node.
fn parse_isolated_port(element: &str) -> Result<PortDecl, XmlError> {
    let mut reader = Reader::from_str(element);
    reader.config_mut().trim_text(true);
    reader.config_mut().allow_dangling_amp = true;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let start = e.into_owned();
                return parse_port(&mut reader, start);
            }
            Ok(Event::Empty(e)) => return parse_port_empty(&e),
            Ok(Event::Eof) => {
                return Err(XmlError::invalid("<Port>", "is empty"));
            }
            Err(err) => return Err(XmlError::malformed(err)),
            _ => {}
        }
    }
}

/// Parse a GenICam XML document into an [`XmlModel`].
///
/// The parser only understands a practical subset of the schema. Unknown tags
/// are skipped which keeps the implementation forward compatible with richer
/// documents.
///
/// Each node element is parsed in isolation: one declaration we cannot make
/// sense of costs that single feature and is recorded in [`XmlModel::skipped`],
/// rather than failing the load and leaving the camera unopenable. Only errors
/// that make the document as a whole unreadable are returned.
pub fn parse(xml: &str) -> Result<XmlModel, XmlError> {
    let xml = strip_bom(xml);
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    // Vendor XML is not ours to fix: a lone `&` in a tooltip must not stop us
    // from opening the camera.
    reader.config_mut().allow_dangling_amp = true;
    let mut buf = Vec::new();
    let mut version = String::from("0.0.0");
    let mut identity = DocumentIdentity::default();
    let mut nodes = Vec::new();
    let mut ports = Vec::new();
    let mut skipped = Vec::new();

    loop {
        // Captured before the read so a node element's slice can be recovered
        // verbatim, start tag included.
        let element_start = reader.buffer_position() as usize;
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => match e.name().as_ref() {
                "RegisterDescription" => {
                    version = schema_version_from(e)?;
                    identity = identity_from(e)?;
                }
                "Group" => {
                    // Group is a transparent container wrapping feature nodes;
                    // let child events surface in the next loop iterations.
                }
                "Port" => {
                    let name = attribute_value(e, "Name")?;
                    reader
                        .read_to_end(QName("Port"))
                        .map_err(XmlError::malformed)?;
                    let element = xml
                        .get(element_start..reader.buffer_position() as usize)
                        .ok_or_else(|| {
                            XmlError::invalid(
                                name.as_deref().unwrap_or("<Port>"),
                                "does not start and end on character boundaries",
                            )
                        });
                    match element.and_then(parse_isolated_port) {
                        Ok(port) => ports.push(port),
                        Err(err) => {
                            tracing::warn!(
                                port = name.as_deref().unwrap_or("<unnamed>"),
                                error = %err,
                                "skipping unparsable port"
                            );
                            skipped.push(SkippedNode {
                                tag: "Port".to_string(),
                                name,
                                error: err.to_string(),
                            });
                        }
                    }
                }
                tag if is_node_tag(tag) => {
                    let tag = tag.to_owned();
                    let name = attribute_value(e, "Name")?;
                    // Consume the element up front: whatever the node parser
                    // makes of it, the document reader stays in step.
                    reader
                        .read_to_end(QName(&tag))
                        .map_err(XmlError::malformed)?;
                    // `get`, not `[..]`: this slice is built from reader
                    // offsets rather than from `xml` itself, and a byte-order
                    // mark used to desynchronise the two (#122). Indexing
                    // panics on a non-character-boundary index; `get` turns the
                    // same disagreement into one skipped feature, which is the
                    // right price to pay in the middle of a camera connect.
                    let element = xml
                        .get(element_start..reader.buffer_position() as usize)
                        .ok_or_else(|| {
                            XmlError::invalid(
                                name.as_deref().unwrap_or(&tag),
                                "does not start and end on character boundaries",
                            )
                        });
                    match element.and_then(parse_isolated_node) {
                        Ok(parsed) => nodes.extend(parsed),
                        Err(err) => {
                            tracing::warn!(
                                tag = %tag,
                                node = name.as_deref().unwrap_or("<unnamed>"),
                                error = %err,
                                "skipping unparsable node"
                            );
                            skipped.push(SkippedNode {
                                tag,
                                name,
                                error: err.to_string(),
                            });
                        }
                    }
                }
                tag => {
                    let unknown = unknown_node(tag, e)?;
                    skip_element(&mut reader, e.name().as_ref())?;
                    if let Some(record) = unknown {
                        skipped.push(record);
                    }
                }
            },
            Ok(Event::Empty(ref e)) => match e.name().as_ref() {
                "RegisterDescription" => {
                    version = schema_version_from(e)?;
                }
                // An empty `<Command/>` has no `<CommandValue>` to write.
                "Command" => {
                    let name = attribute_value(e, "Name")?;
                    let error = missing_command_value(name.as_deref().unwrap_or("<unnamed>"));
                    tracing::warn!(error = %error, "skipping unparsable node");
                    skipped.push(SkippedNode {
                        tag: "Command".to_string(),
                        name,
                        error: error.to_string(),
                    });
                }
                "Category" => {
                    let node = parse_category_empty(e)?;
                    nodes.push(node);
                }
                // Four corpus documents declare `<Port Name="Device"/>`.
                "Port" => match parse_port_empty(e) {
                    Ok(port) => ports.push(port),
                    Err(err) => skipped.push(SkippedNode {
                        tag: "Port".to_string(),
                        name: None,
                        error: err.to_string(),
                    }),
                },
                tag => {
                    if let Some(record) = unknown_node(tag, e)? {
                        skipped.push(record);
                    }
                }
            },
            Ok(Event::Eof) => break,
            Err(err) => return Err(XmlError::malformed(err)),
            _ => {}
        }
        buf.clear();
    }

    if !skipped.is_empty() {
        tracing::warn!(
            count = skipped.len(),
            total = nodes.len() + skipped.len(),
            "some GenApi nodes could not be parsed and were skipped"
        );
    }

    Ok(XmlModel {
        version,
        identity,
        nodes,
        ports,
        skipped,
    })
}

fn schema_version_from(event: &BytesStart<'_>) -> Result<String, XmlError> {
    let major = attribute_value(event, "SchemaMajorVersion")?;
    let minor = attribute_value(event, "SchemaMinorVersion")?;
    let sub = attribute_value(event, "SchemaSubMinorVersion")?;
    let major = major.unwrap_or_else(|| "0".to_string());
    let minor = minor.unwrap_or_else(|| "0".to_string());
    let sub = sub.unwrap_or_else(|| "0".to_string());
    Ok(format!("{major}.{minor}.{sub}"))
}

/// The camera and document version `<RegisterDescription>` names (§2.7).
fn identity_from(event: &BytesStart<'_>) -> Result<DocumentIdentity, XmlError> {
    let text = |name: &str| -> Result<String, XmlError> {
        Ok(attribute_value(event, name)?
            .map(|value| value.trim().to_string())
            .unwrap_or_default())
    };
    let parts = [
        text("MajorVersion")?,
        text("MinorVersion")?,
        text("SubMinorVersion")?,
    ];
    let version = if parts.iter().all(String::is_empty) {
        String::new()
    } else {
        parts
            .map(|part| {
                if part.is_empty() {
                    "0".to_string()
                } else {
                    part
                }
            })
            .join(".")
    };
    Ok(DocumentIdentity {
        vendor_name: text("VendorName")?,
        model_name: text("ModelName")?,
        version,
    })
}

fn handle_start(
    event: &BytesStart<'_>,
    depth: usize,
    schema_version: &mut Option<String>,
    top_level: &mut Vec<String>,
) -> Result<(), XmlError> {
    if depth == 1 && schema_version.is_none() {
        *schema_version = extract_schema_version(event);
    } else if depth == 2 {
        if let Some(name) = attribute_value(event, "Name")? {
            top_level.push(name);
        } else {
            top_level.push(event.name().as_ref().to_string());
        }
    }
    Ok(())
}

fn extract_schema_version(event: &BytesStart<'_>) -> Option<String> {
    let major = attribute_value(event, "SchemaMajorVersion").ok().flatten();
    let minor = attribute_value(event, "SchemaMinorVersion").ok().flatten();
    let sub = attribute_value(event, "SchemaSubMinorVersion")
        .ok()
        .flatten();
    if major.is_none() && minor.is_none() && sub.is_none() {
        None
    } else {
        let major = major.unwrap_or_else(|| "0".to_string());
        let minor = minor.unwrap_or_else(|| "0".to_string());
        let sub = sub.unwrap_or_else(|| "0".to_string());
        Some(format!("{major}.{minor}.{sub}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="2" SchemaSubMinorVersion="3">
            <Category Name="Root">
                <pFeature>Gain</pFeature>
                <pFeature>GainSelector</pFeature>
            </Category>
            <Integer Name="Width">
                <Address>0x0000_0100</Address>
                <Length>4</Length>
                <AccessMode>RW</AccessMode>
                <Min>16</Min>
                <Max>4096</Max>
                <Inc>2</Inc>
            </Integer>
            <Float Name="ExposureTime">
                <Address>0x0000_0200</Address>
                <Length>4</Length>
                <AccessMode>RW</AccessMode>
                <Min>10.0</Min>
                <Max>200000.0</Max>
                <Scale>1/1000</Scale>
                <Offset>0.0</Offset>
            </Float>
            <Enumeration Name="GainSelector">
                <Address>0x0000_0300</Address>
                <Length>2</Length>
                <AccessMode>RW</AccessMode>
                <EnumEntry Name="AnalogAll" Value="0" />
                <EnumEntry Name="DigitalAll" Value="1" />
                <pSelected>Gain</pSelected>
            </Enumeration>
            <Integer Name="Gain">
                <Address>0x0000_0304</Address>
                <Length>2</Length>
                <AccessMode>RW</AccessMode>
                <Min>0</Min>
                <Max>48</Max>
            </Integer>
            <Boolean Name="GammaEnable">
                <Address>0x0000_0400</Address>
                <Length>1</Length>
                <AccessMode>RW</AccessMode>
            </Boolean>
            <Command Name="AcquisitionStart">
                <Address>0x0000_0500</Address>
                <Length>4</Length>
                <CommandValue>1</CommandValue>
            </Command>
        </RegisterDescription>
    "#;

    #[test]
    fn parse_minimal_xml() {
        let info = parse_into_minimal_nodes(FIXTURE).expect("parse xml");
        assert_eq!(info.schema_version.as_deref(), Some("1.2.3"));
        assert_eq!(info.top_level_features.len(), 7);
        assert_eq!(info.top_level_features[0], "Root");
    }

    #[test]
    fn parse_fixture_model() {
        let model = parse(FIXTURE).expect("parse fixture");
        assert_eq!(model.version, "1.2.3");
        assert_eq!(model.nodes.len(), 7);
        match &model.nodes[0] {
            NodeDecl::Category { name, children, .. } => {
                assert_eq!(name, "Root");
                assert_eq!(
                    children,
                    &vec!["Gain".to_string(), "GainSelector".to_string()]
                );
            }
            other => panic!("unexpected node: {other:?}"),
        }
        match &model.nodes[1] {
            NodeDecl::Integer {
                name,
                min,
                max,
                inc,
                ..
            } => {
                assert_eq!(name, "Width");
                assert_eq!(*min, Some(16));
                assert_eq!(*max, Some(4096));
                assert_eq!(*inc, Some(2));
            }
            other => panic!("unexpected node: {other:?}"),
        }
        match &model.nodes[2] {
            NodeDecl::Float {
                name,
                scale,
                offset,
                ..
            } => {
                assert_eq!(name, "ExposureTime");
                assert_eq!(*scale, Some((1, 1000)));
                assert_eq!(*offset, Some(0.0));
            }
            other => panic!("unexpected node: {other:?}"),
        }
        match &model.nodes[3] {
            NodeDecl::Enum {
                name,
                entries,
                selected,
                ..
            } => {
                assert_eq!(name, "GainSelector");
                assert_eq!(entries.len(), 2);
                assert!(matches!(entries[0].value, EnumValueSrc::Literal(0)));
                assert!(matches!(entries[1].value, EnumValueSrc::Literal(1)));
                // GenICam Standard v2.1.1 §2.8.4: the selector names what it
                // selects (backlog GA-03).
                assert_eq!(selected, &["Gain".to_string()]);
            }
            other => panic!("unexpected node: {other:?}"),
        }
        match &model.nodes[4] {
            NodeDecl::Integer {
                name, addressing, ..
            } => {
                assert_eq!(name, "Gain");
                assert_eq!(addressing, &Some(Addressing::fixed(0x304, 2)));
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// GA-17: an `<IntSwissKnife>` embedded in a register is one of its
    /// address terms (GenICam Standard v2.1.1 §2.8.3), declared as a node of
    /// the document under its own name — the schema's node-name key covers
    /// it. A StructReg takes one the same way; one that does not parse costs
    /// its register, recorded as skipped.
    #[test]
    fn an_embedded_intswissknife_is_declared_and_summed() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
                <MaskedIntReg Name="MacHigh">
                    <Address>0x10</Address>
                    <IntSwissKnife Name="MacHighAddress">
                        <pVariable Name="INTERFACE">InterfaceSelector</pVariable>
                        <Formula>(INTERFACE = 0)? 0x0008 : 0x0680</Formula>
                    </IntSwissKnife>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <pPort>Device</pPort>
                    <LSB>31</LSB>
                    <MSB>16</MSB>
                </MaskedIntReg>
                <StructReg Comment="flags">
                    <IntSwissKnife Name="FlagsAddress">
                        <Formula>0x2000 + 4</Formula>
                    </IntSwissKnife>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <pPort>Device</pPort>
                    <StructEntry Name="FlagA"><Bit>0</Bit></StructEntry>
                </StructReg>
                <IntReg Name="Broken">
                    <IntSwissKnife Name="BrokenAddress">
                        <Formula></Formula>
                    </IntSwissKnife>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <pPort>Device</pPort>
                </IntReg>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse");
        let terms = |name: &str| match model.nodes.iter().find(|n| n.name() == name) {
            Some(NodeDecl::Integer {
                addressing: Some(Addressing::Sum { terms, .. }),
                ..
            }) => terms.clone(),
            other => panic!("{name}: {other:?}"),
        };
        assert_eq!(
            terms("MacHigh"),
            [
                AddressTerm::Fixed(0x10),
                AddressTerm::Node("MacHighAddress".to_string())
            ]
        );
        assert_eq!(
            terms("FlagA"),
            [AddressTerm::Node("FlagsAddress".to_string())]
        );
        let knife = |name: &str| match model.nodes.iter().find(|n| n.name() == name) {
            Some(NodeDecl::SwissKnife(knife)) => knife.clone(),
            other => panic!("{name}: {other:?}"),
        };
        let mac = knife("MacHighAddress");
        assert_eq!(mac.output, SkOutput::Integer);
        assert_eq!(mac.expr, "(INTERFACE = 0)? 0x0008 : 0x0680");
        assert_eq!(
            mac.variables,
            [("INTERFACE".to_string(), "InterfaceSelector".to_string())]
        );
        assert_eq!(knife("FlagsAddress").expr, "0x2000 + 4");

        assert!(model.nodes.iter().all(|n| n.name() != "Broken"));
        assert!(model.nodes.iter().all(|n| n.name() != "BrokenAddress"));
        assert!(
            model
                .skipped
                .iter()
                .any(|s| s.name.as_deref() == Some("Broken")),
            "{:?}",
            model.skipped
        );
    }

    #[test]
    fn parse_swissknife_node() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Integer Name="GainRaw">
                    <Address>0x3000</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Min>0</Min>
                    <Max>1000</Max>
                </Integer>
                <Float Name="Offset">
                    <Address>0x3008</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Min>-100.0</Min>
                    <Max>100.0</Max>
                </Float>
                <SwissKnife Name="ComputedGain">
                    <Expression>(GainRaw * 0.5) + Offset</Expression>
                    <pVariable Name="GainRaw">GainRaw</pVariable>
                    <pVariable Name="Offset">Offset</pVariable>
                    <Output>Float</Output>
                </SwissKnife>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse swissknife xml");
        assert_eq!(model.nodes.len(), 3);
        let swiss = model
            .nodes
            .iter()
            .find_map(|decl| match decl {
                NodeDecl::SwissKnife(node) => Some(node),
                _ => None,
            })
            .expect("swissknife present");
        assert_eq!(swiss.name, "ComputedGain");
        assert_eq!(swiss.expr, "(GainRaw * 0.5) + Offset");
        assert_eq!(swiss.output, SkOutput::Float);
        assert_eq!(swiss.variables.len(), 2);
        assert_eq!(
            swiss.variables[0],
            ("GainRaw".to_string(), "GainRaw".to_string())
        );
        assert_eq!(
            swiss.variables[1],
            ("Offset".to_string(), "Offset".to_string())
        );
    }

    #[test]
    fn parse_int_swissknife_with_hex_and_ampersand() {
        // Test that &amp; is decoded to & and hex literals are supported.
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <IntSwissKnife Name="PayloadSize">
                    <pVariable Name="W">Width</pVariable>
                    <pVariable Name="H">Height</pVariable>
                    <pVariable Name="PF">PixelFormat</pVariable>
                    <Formula>W * H * ((PF>>16)&amp;0xFF) / 8</Formula>
                </IntSwissKnife>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse intswissknife");
        assert_eq!(model.nodes.len(), 1);
        let swiss = model
            .nodes
            .iter()
            .find_map(|decl| match decl {
                NodeDecl::SwissKnife(node) => Some(node),
                _ => None,
            })
            .expect("swissknife present");
        assert_eq!(swiss.name, "PayloadSize");
        // &amp; should be decoded to &
        assert!(
            swiss.expr.contains('&'),
            "expression should contain decoded '&': {}",
            swiss.expr
        );
        assert!(
            swiss.expr.contains("0xFF"),
            "expression should contain hex literal: {}",
            swiss.expr
        );
    }

    #[test]
    fn parse_enum_entry_with_pvalue() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Enumeration Name="Mode">
                    <Address>0x0000_4000</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <EnumEntry Name="Fixed10">
                        <Value>10</Value>
                    </EnumEntry>
                    <EnumEntry Name="DynFromReg">
                        <pValue>RegModeVal</pValue>
                    </EnumEntry>
                </Enumeration>
                <Integer Name="RegModeVal">
                    <Address>0x0000_4100</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Min>0</Min>
                    <Max>65535</Max>
                </Integer>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse enum pvalue");
        assert_eq!(model.nodes.len(), 2);
        match &model.nodes[0] {
            NodeDecl::Enum { entries, .. } => {
                assert_eq!(entries.len(), 2);
                assert!(matches!(entries[0].value, EnumValueSrc::Literal(10)));
                match &entries[1].value {
                    EnumValueSrc::FromNode(node) => assert_eq!(node, "RegModeVal"),
                    other => panic!("unexpected entry value: {other:?}"),
                }
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// `<Address>` and `<pAddress>` on the same register are summed, in the
    /// order they were declared.
    ///
    /// FLIR and Point Grey write exactly this shape — `<pAddress>` for the
    /// block base, `<Address>` for the offset within it — and dropping either
    /// term reads the wrong register (issue #35).
    #[test]
    fn address_terms_are_summed() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Integer Name="RegAddr">
                    <Address>0x2000</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Min>0</Min>
                    <Max>65535</Max>
                </Integer>
                <Integer Name="Gain">
                    <pAddress>RegAddr</pAddress>
                    <Address>0x00000008</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Min>0</Min>
                    <Max>255</Max>
                </Integer>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse indirect xml");
        assert_eq!(model.nodes.len(), 2);
        match &model.nodes[0] {
            NodeDecl::Integer {
                name, addressing, ..
            } => {
                assert_eq!(name, "RegAddr");
                assert_eq!(addressing.as_ref(), Some(&Addressing::fixed(0x2000, 4)));
            }
            other => panic!("unexpected node: {other:?}"),
        }
        match &model.nodes[1] {
            NodeDecl::Integer {
                name, addressing, ..
            } => {
                assert_eq!(name, "Gain");
                match addressing {
                    Some(Addressing::Sum { terms, len, .. }) => {
                        assert_eq!(
                            terms,
                            &[AddressTerm::Node("RegAddr".into()), AddressTerm::Fixed(0x8),]
                        );
                        assert_eq!(*len, 4);
                    }
                    other => panic!("expected summed addressing, got {other:?}"),
                }
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// `<pIndex>` contributes an index scaled by its stride.
    #[test]
    fn parse_p_index_term() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <MaskedIntReg Name="RegTriggerInqDelay">
                    <Address>0x13400</Address>
                    <pIndex Offset="64">IntTriggerSelector</pIndex>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <Bit>30</Bit>
                </MaskedIntReg>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse pIndex xml");
        match &model.nodes[0] {
            NodeDecl::Integer { addressing, .. } => match addressing {
                Some(Addressing::Sum { terms, .. }) => assert_eq!(
                    terms,
                    &[
                        AddressTerm::Fixed(0x13400),
                        AddressTerm::Index {
                            node: "IntTriggerSelector".into(),
                            offset: IndexOffset::Fixed(64),
                        },
                    ]
                ),
                other => panic!("expected summed addressing, got {other:?}"),
            },
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// A `<StructReg>` shares its address terms with every `<StructEntry>`.
    ///
    /// Point Grey declares `<Address>` next to `<pAddress>` here; before the
    /// additive model the base was dropped and all 38 inquiry bits in the
    /// document read register 0.
    #[test]
    fn struct_reg_inherits_all_address_terms() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <StructReg Comment="Gain Inquiry Register">
                    <Address>0x520</Address>
                    <pAddress>CamRegBaseAddress</pAddress>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <Endianess>BigEndian</Endianess>
                    <StructEntry Name="GainPresInq_Bit"><Bit>0</Bit></StructEntry>
                    <StructEntry Name="GainAutoInq_Bit"><Bit>6</Bit></StructEntry>
                </StructReg>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse struct reg");
        assert_eq!(model.nodes.len(), 2);
        for node in &model.nodes {
            match node {
                NodeDecl::Integer { addressing, .. } => match addressing {
                    Some(Addressing::Sum { terms, len, .. }) => {
                        assert_eq!(
                            terms,
                            &[
                                AddressTerm::Fixed(0x520),
                                AddressTerm::Node("CamRegBaseAddress".into()),
                            ]
                        );
                        assert_eq!(*len, 4);
                    }
                    other => panic!("expected summed addressing, got {other:?}"),
                },
                other => panic!("unexpected node: {other:?}"),
            }
        }
    }

    /// A `<StructReg>` with no address at all is dropped rather than silently
    /// pointed at register zero.
    #[test]
    fn struct_reg_without_address_is_skipped() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <StructReg>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <StructEntry Name="SomeInq_Bit"><Bit>0</Bit></StructEntry>
                </StructReg>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("document still parses");
        assert!(model.nodes.is_empty());
        assert_eq!(model.skipped.len(), 1);
        assert!(model.skipped[0].error.contains("Address"));
    }

    #[test]
    fn parse_indirect_float_is_scaled_integer() {
        // Regression test: indirect <Float> with Length=4 and no
        // <Scale>/<Offset> must NOT be reclassified as IEEE 754. Pointer-
        // backed float features on real cameras are almost always scaled
        // integer registers; silently decoding their bytes as IEEE 754
        // corrupts the value.
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Integer Name="RegAddr">
                    <Address>0x2000</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                </Integer>
                <Float Name="Exposure">
                    <pAddress>RegAddr</pAddress>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                </Float>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse indirect float");
        let float = model
            .nodes
            .iter()
            .find(|n| matches!(n, NodeDecl::Float { name, .. } if name == "Exposure"))
            .expect("Exposure node");
        match float {
            NodeDecl::Float {
                encoding,
                addressing,
                ..
            } => {
                assert!(
                    matches!(
                        addressing,
                        Some(Addressing::Sum { terms, .. })
                            if terms.iter().any(|t| matches!(t, AddressTerm::Node(_)))
                    ),
                    "expected a pAddress term"
                );
                assert_eq!(*encoding, FloatEncoding::ScaledInteger);
            }
            _ => unreachable!(),
        }
    }

    /// Big-endian `<LSB>`/`<MSB>` are counted **from the MSB**, so a
    /// conformant document has `<LSB>` >= `<MSB>` and the pair's *minimum* is
    /// the offset of the field's most significant bit.
    ///
    /// The fixture is real: `AVT_Manta_G125B.xml` declares GigE Vision's
    /// bootstrap `GevSCPSPacketSize` at `0xD04` exactly this way, and the
    /// standard fixes that register's layout — the packet size is the *low*
    /// 16 bits. `viva_genapi::bitops` turns `bit_offset = 16` over 4 bytes into
    /// `shift = 32 - 16 - 16 = 0`, i.e. the low half. The end-to-end decode is
    /// asserted in `viva-genapi`, which owns the extraction.
    ///
    /// This test previously used `<Lsb>8</Lsb><Msb>15</Msb>` with `BigEndian` —
    /// a shape that appears **zero** times in the 38-document vendor corpus and
    /// is inverted against its own byte order. It encoded the issue-#120 defect
    /// rather than catching it.
    #[test]
    fn parse_integer_bitfield_big_endian() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Integer Name="RegSCPSPacketSize">
                    <Address>0xD04</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <LSB>31</LSB>
                    <MSB>16</MSB>
                    <Endianess>BigEndian</Endianess>
                </Integer>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse big-endian bitfield");
        assert_eq!(model.nodes.len(), 1);
        match &model.nodes[0] {
            NodeDecl::Integer { len, bitfield, .. } => {
                assert_eq!(*len, 4);
                let field = bitfield.as_ref().expect("bitfield present");
                assert_eq!(field.byte_order, ByteOrder::Big);
                assert_eq!(field.bit_length, 16);
                assert_eq!(field.bit_offset, 16);
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// `<Bit>` is `<LSB>` and `<MSB>` at the same index, so it inherits the same
    /// orientation: on a big-endian register `<Bit>0</Bit>` is the *most*
    /// significant bit.
    ///
    /// This is the exact shape behind issue #120 — FLIR gates `ExposureTime` on
    /// three such registers sharing one 32-bit word at `0x000C1000`.
    #[test]
    fn parse_big_endian_single_bit_is_counted_from_the_msb() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Integer Name="ExposureTime_Imp">
                    <Address>0x000C1000</Address>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <Bit>0</Bit>
                    <Endianess>BigEndian</Endianess>
                </Integer>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse big-endian single bit");
        match &model.nodes[0] {
            NodeDecl::Integer { bitfield, .. } => {
                let field = bitfield.as_ref().expect("bitfield present");
                assert_eq!(field.bit_length, 1);
                // Offset from the MSB, so `bitops` shifts by 31 and reads the
                // top bit. Before #120 this was 31, which shifted by 0.
                assert_eq!(field.bit_offset, 0);
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// The GenICam schema spells the bit-range elements `LSB` and `MSB`, and
    /// every one of the 1 419 declarations inside register nodes across the
    /// vendor corpus uses that spelling — none uses `Lsb`.
    ///
    /// `parsers::numeric` matched only the mixed-case form, so it dropped the
    /// bit range from every `<MaskedIntReg>` in every real document and read the
    /// whole register instead. `parsers::struct_reg` already accepted both,
    /// which is another way the two bitfield paths had drifted apart. Both
    /// spellings must parse, and to the same field.
    #[test]
    fn both_spellings_of_lsb_and_msb_are_accepted() {
        fn bitfield_of(lsb_tag: &str, msb_tag: &str) -> BitField {
            let xml = format!(
                r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="1">
                     <MaskedIntReg Name="Field">
                       <Address>0xD04</Address><Length>4</Length><AccessMode>RW</AccessMode>
                       <{lsb_tag}>31</{lsb_tag}><{msb_tag}>16</{msb_tag}>
                       <Endianess>BigEndian</Endianess>
                     </MaskedIntReg>
                   </RegisterDescription>"#
            );
            let model = parse(&xml).expect("parse");
            match &model.nodes[0] {
                NodeDecl::Integer { bitfield, .. } => *bitfield.as_ref().expect("bitfield present"),
                other => panic!("unexpected node: {other:?}"),
            }
        }

        let schema = bitfield_of("LSB", "MSB");
        let mixed = bitfield_of("Lsb", "Msb");
        assert_eq!(schema.bit_offset, 16);
        assert_eq!(schema.bit_length, 16);
        assert_eq!(schema, mixed);
    }

    /// Both spellings must reach the `<Boolean>` parser too, not only the
    /// numeric one.
    ///
    /// `<Boolean>` is parsed by `parsers::symbolic`, a different function from
    /// the `<Integer>`/`<MaskedIntReg>` path, and it matched the shared
    /// `TAG_LSB`/`TAG_MSB` constants. Renaming those to the schema spelling for
    /// GA-22 therefore *swapped* which spelling worked here instead of
    /// accepting both — and a register-backed Boolean wider than one byte whose
    /// bit range is dropped is not merely misread, it fails
    /// `Boolean node {name} requires explicit bitfield metadata` and is skipped
    /// outright. Caught in review on
    /// [#124](https://github.com/VitalyVorobyev/viva-genicam/pull/124).
    #[test]
    fn boolean_accepts_both_spellings_of_lsb_and_msb() {
        fn flag_bitfield(lsb_tag: &str, msb_tag: &str) -> BitField {
            let xml = format!(
                r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="1">
                     <Boolean Name="Flag">
                       <Address>0x2000</Address><Length>4</Length><AccessMode>RW</AccessMode>
                       <{lsb_tag}>31</{lsb_tag}><{msb_tag}>31</{msb_tag}>
                       <Endianess>BigEndian</Endianess>
                     </Boolean>
                   </RegisterDescription>"#
            );
            let model = parse(&xml).expect("parse");
            assert!(model.skipped.is_empty(), "skipped: {:?}", model.skipped);
            match &model.nodes[0] {
                NodeDecl::Boolean { bitfield, .. } => *bitfield.as_ref().expect("bitfield present"),
                other => panic!("unexpected node: {other:?}"),
            }
        }

        let schema = flag_bitfield("LSB", "MSB");
        let mixed = flag_bitfield("Lsb", "Msb");
        // Index 31 from the MSB of a 4-byte register is the least significant
        // bit, so `bitops` shifts by zero.
        assert_eq!(schema.bit_offset, 31);
        assert_eq!(schema.bit_length, 1);
        assert_eq!(schema, mixed);
    }

    /// `<Mask>` is the one bitfield source that stays LSB-relative under `Big`,
    /// because it is a literal register value rather than a GenICam bit index.
    ///
    /// It has zero corpus occurrences, so only this test keeps the distinction
    /// honest: the #120 fix removes the endianness conversion for `<LSB>`/
    /// `<MSB>`/`<Bit>` and must **keep** it here.
    #[test]
    fn big_endian_mask_stays_lsb_relative() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Integer Name="Masked">
                    <Address>0x3000</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Mask>0x0000FF00</Mask>
                    <Endianess>BigEndian</Endianess>
                </Integer>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse big-endian mask");
        match &model.nodes[0] {
            NodeDecl::Integer { bitfield, .. } => {
                let field = bitfield.as_ref().expect("bitfield present");
                assert_eq!(field.byte_order, ByteOrder::Big);
                assert_eq!(field.bit_length, 8);
                // Bits 8..15 counted from the LSB are bits 16..23 from the MSB.
                assert_eq!(field.bit_offset, 16);
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }
    #[test]
    fn parse_boolean_bitfield_default_length() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Boolean Name="Flag">
                    <Address>0x2000</Address>
                    <Length>1</Length>
                    <AccessMode>RW</AccessMode>
                    <Bit>3</Bit>
                </Boolean>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse boolean bitfield");
        assert_eq!(model.nodes.len(), 1);
        match &model.nodes[0] {
            NodeDecl::Boolean { len, bitfield, .. } => {
                assert_eq!(*len, 1);
                let bf = bitfield.as_ref().expect("bitfield present");
                assert_eq!(bf.byte_order, ByteOrder::Little);
                assert_eq!(bf.bit_length, 1);
                assert_eq!(bf.bit_offset, 3);
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// GA-28: `<Endianess>` on a plain `<IntReg>` used to go only into the
    /// bitfield builder, which discards it when nothing sets a bit range — so
    /// 311 declarations across 16 of the 38 corpus documents decoded
    /// byte-swapped. All three spellings the parser accepts are checked,
    /// because vendors use all three.
    #[test]
    fn plain_integer_records_its_declared_byte_order() {
        for tag in ["Endianess", "Endianness", "ByteOrder"] {
            let xml = format!(
                r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <IntReg Name="Reg">
                    <Address>0x3000</Address>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <{tag}>LittleEndian</{tag}>
                </IntReg>
            </RegisterDescription>
        "#
            );

            let model = parse(&xml).unwrap_or_else(|err| panic!("parse <{tag}>: {err}"));
            match &model.nodes[0] {
                NodeDecl::Integer {
                    byte_order,
                    bitfield,
                    ..
                } => {
                    assert_eq!(*byte_order, ByteOrder::Little, "<{tag}>");
                    // No <LSB>/<MSB>/<Bit>/<Mask>, so there is no bitfield to
                    // have carried the order — which is the whole defect.
                    assert!(bitfield.is_none(), "<{tag}>");
                }
                other => panic!("unexpected node: {other:?}"),
            }
        }
    }

    /// GenICam's default is big-endian, and a document that says nothing must
    /// keep getting it.
    #[test]
    fn plain_integer_without_endianness_defaults_to_big() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <IntReg Name="Reg">
                    <Address>0x3000</Address>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                </IntReg>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse");
        match &model.nodes[0] {
            NodeDecl::Integer { byte_order, .. } => assert_eq!(*byte_order, ByteOrder::Big),
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// Negative control. A masked register takes the bitfield path, which
    /// already handled byte order and must keep doing so — the decl field is
    /// recorded but not consulted. Asserting both stops a later refactor
    /// quietly routing masked registers through the new path.
    #[test]
    fn masked_integer_keeps_the_bitfield_byte_order_path() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <IntReg Name="Reg">
                    <Address>0x3000</Address>
                    <Length>4</Length>
                    <AccessMode>RO</AccessMode>
                    <Endianess>LittleEndian</Endianess>
                    <LSB>15</LSB>
                    <MSB>0</MSB>
                </IntReg>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse");
        match &model.nodes[0] {
            NodeDecl::Integer {
                byte_order,
                bitfield,
                ..
            } => {
                assert_eq!(*byte_order, ByteOrder::Little);
                let field = bitfield.as_ref().expect("bitfield present");
                assert_eq!(field.byte_order, ByteOrder::Little);
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    #[test]
    fn parse_integer_bitfield_mask() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Integer Name="Masked">
                    <Address>0x3000</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Min>0</Min>
                    <Max>65535</Max>
                    <Mask>0x0000FF00</Mask>
                </Integer>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse mask bitfield");
        assert_eq!(model.nodes.len(), 1);
        match &model.nodes[0] {
            NodeDecl::Integer { bitfield, .. } => {
                let field = bitfield.as_ref().expect("bitfield present");
                assert_eq!(field.byte_order, ByteOrder::Little);
                assert_eq!(field.bit_length, 8);
                assert_eq!(field.bit_offset, 8);
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    #[test]
    fn parse_node_metadata() {
        const XML: &str = r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="0">
                <Integer Name="Width">
                    <Address>0x100</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Min>16</Min>
                    <Max>4096</Max>
                    <Visibility>Expert</Visibility>
                    <Description>Image width in pixels.</Description>
                    <ToolTip>Width of the acquired image</ToolTip>
                    <DisplayName>Image Width</DisplayName>
                    <Representation>Linear</Representation>
                </Integer>
                <Float Name="Gain">
                    <Address>0x200</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Min>0.0</Min>
                    <Max>48.0</Max>
                    <Unit>dB</Unit>
                    <Visibility>Beginner</Visibility>
                    <Representation>Logarithmic</Representation>
                </Float>
                <Category Name="Root">
                    <Visibility>Guru</Visibility>
                    <Description>Top-level category</Description>
                    <pFeature>Width</pFeature>
                    <pFeature>Gain</pFeature>
                </Category>
                <Enumeration Name="PixelFormat">
                    <Address>0x300</Address>
                    <Length>4</Length>
                    <AccessMode>RW</AccessMode>
                    <Visibility>Beginner</Visibility>
                    <ToolTip>Pixel format selector</ToolTip>
                    <EnumEntry Name="Mono8" Value="0" />
                </Enumeration>
            </RegisterDescription>
        "#;

        let model = parse(XML).expect("parse metadata xml");
        assert_eq!(model.nodes.len(), 4);

        // Integer with full metadata
        match &model.nodes[0] {
            NodeDecl::Integer { name, meta, .. } => {
                assert_eq!(name, "Width");
                assert_eq!(meta.visibility, Visibility::Expert);
                assert_eq!(meta.description.as_deref(), Some("Image width in pixels."));
                assert_eq!(meta.tooltip.as_deref(), Some("Width of the acquired image"));
                assert_eq!(meta.display_name.as_deref(), Some("Image Width"));
                assert_eq!(meta.representation, Some(Representation::Linear));
            }
            other => panic!("unexpected node: {other:?}"),
        }

        // Float with visibility + representation
        match &model.nodes[1] {
            NodeDecl::Float { name, meta, .. } => {
                assert_eq!(name, "Gain");
                assert_eq!(meta.visibility, Visibility::Beginner);
                assert_eq!(meta.representation, Some(Representation::Logarithmic));
                assert!(meta.description.is_none());
            }
            other => panic!("unexpected node: {other:?}"),
        }

        // Category with visibility + description
        match &model.nodes[2] {
            NodeDecl::Category { name, meta, .. } => {
                assert_eq!(name, "Root");
                assert_eq!(meta.visibility, Visibility::Guru);
                assert_eq!(meta.description.as_deref(), Some("Top-level category"));
            }
            other => panic!("unexpected node: {other:?}"),
        }

        // Enum with visibility + tooltip
        match &model.nodes[3] {
            NodeDecl::Enum { name, meta, .. } => {
                assert_eq!(name, "PixelFormat");
                assert_eq!(meta.visibility, Visibility::Beginner);
                assert_eq!(meta.tooltip.as_deref(), Some("Pixel format selector"));
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// Wrap a node fragment in a minimal document and parse it.
    fn parse_fragment(node: &str) -> XmlModel {
        let xml = format!(
            r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">{node}</RegisterDescription>"#
        );
        parse(&xml).expect("parse fragment")
    }

    fn string_decl(model: &XmlModel, name: &str) -> StringDecl {
        match model.nodes.iter().find(|n| n.name() == name) {
            Some(NodeDecl::String(decl)) => decl.clone(),
            other => panic!("{name}: not a string: {other:?}"),
        }
    }

    /// GenICam Standard v2.1.1 §2.8.12 and the GenApi schema: a `<String>`
    /// has no register; it holds a `<Value>` or names a `<pValue>`. Parsed as
    /// a `<StringReg>`, the mvBlueFOX3-2004G's `DeviceFirmwareVersion` got
    /// address 0, length 0, and read empty.
    #[test]
    fn a_string_keeps_its_p_value_or_its_value_and_has_no_register() {
        let model = parse_fragment(
            r#"<String Name="DeviceFirmwareVersion"><pIsImplemented>QO</pIsImplemented><pValue>DBB</pValue></String>
               <String Name="StringNodeB"><Value>Hello World!</Value></String>
               <StringReg Name="DBB"><Address>0x1000134</Address><Length>32</Length><AccessMode>RO</AccessMode></StringReg>"#,
        );
        assert!(model.skipped.is_empty(), "{:?}", model.skipped);
        let delegating = string_decl(&model, "DeviceFirmwareVersion");
        assert_eq!(delegating.pvalue.as_deref(), Some("DBB"));
        assert!(delegating.addressing.is_none());
        assert_eq!(delegating.access, AccessMode::RW, "a String declares none");
        assert!(
            delegating.meta.ignored.is_empty(),
            "{:?}",
            delegating.meta.ignored
        );
        let floating = string_decl(&model, "StringNodeB");
        assert_eq!(floating.value.as_deref(), Some("Hello World!"));
        assert!(floating.addressing.is_none());
        let register = string_decl(&model, "DBB");
        assert_eq!(register.access, AccessMode::RO);
        assert_eq!(register.addressing.map(|a| a.byte_len()), Some(32));
    }

    /// The schema requires one of the two; a `<String>` with neither has no
    /// value at all, and is skipped with the reason rather than read as an
    /// empty register.
    #[test]
    fn a_string_with_neither_value_nor_p_value_is_skipped() {
        let model = parse_fragment(r#"<String Name="Nothing"><ToolTip>t</ToolTip></String>"#);
        assert!(model.nodes.is_empty());
        assert_eq!(model.skipped.len(), 1);
        assert!(
            model.skipped[0].error.contains("<Value> or <pValue>"),
            "{:?}",
            model.skipped
        );
    }

    /// GenICam Standard v2.1.1 §2.8.3's `<pLength>` on a `<StringReg>`:
    /// Basler's acA1600-20gm `DeviceFirmwareVersion` and FLIR's
    /// `ChunkSerialData`. It used to be read past, leaving a length of 0.
    #[test]
    fn a_string_reg_keeps_its_p_length() {
        let model = parse_fragment(
            r#"<StringReg Name="DeviceFirmwareVersion"><Address>0xf2f01014</Address><pLength>DeviceFirmwareVersion_InqLengthFao</pLength><AccessMode>RO</AccessMode></StringReg>"#,
        );
        let decl = string_decl(&model, "DeviceFirmwareVersion");
        let addressing = decl.addressing.expect("a register");
        assert_eq!(
            addressing.length_node(),
            Some("DeviceFirmwareVersion_InqLengthFao")
        );
        assert!(decl.meta.ignored.is_empty(), "{:?}", decl.meta.ignored);
    }

    /// `<pLength>` on an `<IntReg>`: the Lucid TRT009S's event frame IDs
    /// (`N248`/`N252`, behind `EventExposureStartFrameID`) are 2 or 8 bytes,
    /// as the extended-ID bit says. It used to be read past, leaving the
    /// default 4.
    #[test]
    fn an_int_reg_keeps_its_p_length() {
        let model = parse_fragment(
            r#"<IntReg Name="N248"><pAddress>N256</pAddress><pLength>N257</pLength><AccessMode>RO</AccessMode><pPort>EventPort</pPort><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>"#,
        );
        match model.nodes.iter().find(|n| n.name() == "N248") {
            Some(NodeDecl::Integer {
                addressing: Some(addressing),
                len,
                meta,
                ..
            }) => {
                assert_eq!(addressing.length_node(), Some("N257"));
                assert_eq!(*len, 0);
                assert!(meta.ignored.is_empty(), "{:?}", meta.ignored);
            }
            other => panic!("not an addressed integer: {other:?}"),
        }
    }

    /// A bit field has to be placed within a length known when the document
    /// is read, so a `<MaskedIntReg>` whose length only a `<pLength>` gives
    /// is skipped with the reason, not with "zero-length register".
    #[test]
    fn a_masked_int_reg_with_only_a_p_length_is_skipped_with_the_reason() {
        let model = parse_fragment(
            r#"<MaskedIntReg Name="Field"><Address>0x10</Address><pLength>Len</pLength><Bit>3</Bit></MaskedIntReg>"#,
        );
        assert!(model.nodes.is_empty());
        assert!(
            model.skipped[0].error.contains("only its <pLength> gives"),
            "{:?}",
            model.skipped
        );
    }

    /// H-2: a child element no parser interprets is recorded on its node, in
    /// document order, and listed for the whole document — the class of loss
    /// a `<String>`'s `<pValue>` fell into.
    #[test]
    fn an_element_no_parser_reads_is_recorded_on_its_node() {
        let model = parse_fragment(
            r#"<Integer Name="Gain">
                 <Extension><Vendor>1</Vendor></Extension>
                 <pValue>GainReg</pValue>
                 <DocuURL>http://example.com</DocuURL>
               </Integer>
               <Enumeration Name="Mode">
                 <EnumEntry Name="Off"><Value>0</Value><NumericValue>0</NumericValue></EnumEntry>
                 <Value>0</Value>
               </Enumeration>
               <Port Name="Device"><ToolTip>the device</ToolTip></Port>"#,
        );
        assert_eq!(
            model.ignored(),
            vec![
                IgnoredElement::new("Gain", "Integer", "Extension"),
                IgnoredElement::new("Gain", "Integer", "DocuURL"),
                IgnoredElement::new("Mode", "Enum", "EnumEntry/NumericValue"),
                IgnoredElement::new("Device", "Port", "ToolTip"),
            ]
        );
    }

    /// GenICam Standard v2.1.1 §2.8.6: each entry "gets [...] all elements
    /// from the StructReg node which are not present already in the
    /// <StructEntry> element". 202 corpus `<StructReg>`s declare a
    /// `<Visibility>`, which their entries used to lose.
    #[test]
    fn a_struct_entry_inherits_what_its_struct_reg_declares() {
        let model = parse_fragment(
            r#"<StructReg Comment="Inq">
                 <Address>0x10</Address><Length>4</Length><AccessMode>RO</AccessMode>
                 <Visibility>Invisible</Visibility><ToolTip>shared</ToolTip><Extension/>
                 <StructEntry Name="A"><Bit>0</Bit></StructEntry>
                 <StructEntry Name="B"><Bit>1</Bit><Visibility>Guru</Visibility></StructEntry>
               </StructReg>"#,
        );
        let meta = |name: &str| {
            model
                .nodes
                .iter()
                .find(|n| n.name() == name)
                .expect(name)
                .meta()
                .clone()
        };
        assert_eq!(meta("A").visibility, Visibility::Invisible);
        assert_eq!(meta("A").tooltip.as_deref(), Some("shared"));
        assert_eq!(meta("B").visibility, Visibility::Guru, "its own wins");
        assert_eq!(meta("A").ignored, vec!["Extension".to_string()]);
    }

    /// GenICam Standard v2.1.1 §2.8.9: a `<Float>` declares `<Inc>` or
    /// `<pInc>`, as an `<Integer>` does.
    #[test]
    fn a_float_keeps_its_increment() {
        let model = parse_fragment(
            r#"<Float Name="A"><Value>1</Value><Inc>0.5</Inc></Float>
               <Float Name="B"><pValue>R</pValue><pInc>RInc</pInc></Float>"#,
        );
        let float = |name: &str| match model.nodes.iter().find(|n| n.name() == name) {
            Some(NodeDecl::Float { inc, p_inc, .. }) => (*inc, p_inc.clone()),
            other => panic!("{name}: {other:?}"),
        };
        assert_eq!(float("A"), (Some(0.5), None));
        assert_eq!(float("B"), (None, Some("RInc".to_string())));
        assert!(model.ignored().is_empty(), "{:?}", model.ignored());
    }

    /// GenICam Standard v2.1.1 §2.8.6: an entry takes every element of its
    /// `<StructReg>` it does not declare itself, `<pIsImplemented>`,
    /// `<pIsAvailable>` and `<pIsLocked>` included; one it declares wins.
    #[test]
    fn a_struct_entry_takes_its_predicates_from_itself_or_its_struct_reg() {
        let model = parse_fragment(
            r#"<StructReg Comment="R">
                 <Address>0x10</Address><Length>4</Length><AccessMode>RW</AccessMode>
                 <pIsAvailable>RegAvail</pIsAvailable><pIsLocked>RegLock</pIsLocked>
                 <StructEntry Name="Inherits"><Bit>0</Bit></StructEntry>
                 <StructEntry Name="Own">
                   <pIsImplemented>OwnImpl</pIsImplemented><pIsAvailable>OwnAvail</pIsAvailable>
                   <Bit>1</Bit>
                 </StructEntry>
               </StructReg>"#,
        );
        let predicates = |name: &str| match model.nodes.iter().find(|n| n.name() == name) {
            Some(NodeDecl::Integer { predicates, .. }) => predicates.clone(),
            other => panic!("{name}: {other:?}"),
        };
        let inherits = predicates("Inherits");
        assert_eq!(inherits.p_is_implemented, None);
        assert_eq!(inherits.p_is_available.as_deref(), Some("RegAvail"));
        assert_eq!(inherits.p_is_locked.as_deref(), Some("RegLock"));
        let own = predicates("Own");
        assert_eq!(own.p_is_implemented.as_deref(), Some("OwnImpl"));
        assert_eq!(own.p_is_available.as_deref(), Some("OwnAvail"));
        assert_eq!(own.p_is_locked.as_deref(), Some("RegLock"));
        assert!(model.ignored().is_empty(), "{:?}", model.ignored());
    }

    /// GA-14: `<Streamable>` on every node kind that GenICam Standard v2.1.1
    /// §3.2 gives a Streamable default — the numeric, symbolic and string
    /// features, the register types and the struct entries. `No`, an absent
    /// element and the empty `<Streamable/>` Basler's acA1600 declares on
    /// `GlobalResetReleaseModeEnable` are all not streamable: the schema's
    /// values are `Yes` and `No`, and the default is `No`.
    #[test]
    fn streamable_is_read_on_every_node_kind_that_carries_it() {
        let model = parse_fragment(
            r#"<Integer Name="I"><Streamable>Yes</Streamable><Value>1</Value></Integer>
            <IntReg Name="IR"><Streamable>Yes</Streamable><Address>0x0</Address><Length>4</Length><AccessMode>RW</AccessMode></IntReg>
            <MaskedIntReg Name="M"><Streamable>Yes</Streamable><Address>0x4</Address><Length>4</Length><AccessMode>RW</AccessMode><Bit>0</Bit></MaskedIntReg>
            <Float Name="F"><Streamable>Yes</Streamable><Value>1.0</Value></Float>
            <FloatReg Name="FR"><Streamable>Yes</Streamable><Address>0x8</Address><Length>4</Length><AccessMode>RW</AccessMode></FloatReg>
            <Enumeration Name="E"><Streamable>Yes</Streamable><EnumEntry Name="A"><Value>0</Value></EnumEntry><pValue>IR</pValue></Enumeration>
            <Boolean Name="B"><Streamable> Yes </Streamable><pValue>IR</pValue></Boolean>
            <StringReg Name="S"><Streamable>Yes</Streamable><Address>0x10</Address><Length>8</Length><AccessMode>RW</AccessMode></StringReg>
            <Register Name="R"><Streamable>Yes</Streamable><Address>0x20</Address><Length>8</Length><AccessMode>RW</AccessMode></Register>
            <Converter Name="C"><Streamable>Yes</Streamable><FormulaTo>FROM</FormulaTo><FormulaFrom>TO</FormulaFrom><pValue>IR</pValue></Converter>
            <IntConverter Name="IC"><Streamable>Yes</Streamable><FormulaTo>FROM</FormulaTo><FormulaFrom>TO</FormulaFrom><pValue>IR</pValue></IntConverter>
            <IntSwissKnife Name="ISK"><Streamable>Yes</Streamable><pVariable Name="X">IR</pVariable><Formula>X</Formula></IntSwissKnife>
            <SwissKnife Name="SK"><Streamable>Yes</Streamable><pVariable Name="X">IR</pVariable><Formula>X</Formula></SwissKnife>
            <StructReg Comment="pair"><Address>0x30</Address><Length>4</Length><AccessMode>RW</AccessMode>
              <StructEntry Name="SE"><Streamable>Yes</Streamable><Bit>0</Bit></StructEntry>
              <StructEntry Name="SE2"><Bit>1</Bit></StructEntry>
            </StructReg>
            <Integer Name="No"><Streamable>No</Streamable><Value>1</Value></Integer>
            <Integer Name="Empty"><Streamable/><Value>1</Value></Integer>
            <Integer Name="Absent"><Value>1</Value></Integer>"#,
        );
        assert!(model.skipped.is_empty(), "{:?}", model.skipped);
        let streamable: Vec<&str> = model
            .nodes
            .iter()
            .filter(|node| node.meta().streamable)
            .map(NodeDecl::name)
            .collect();
        assert_eq!(
            streamable,
            [
                "I", "IR", "M", "F", "FR", "E", "B", "S", "R", "C", "IC", "ISK", "SK", "SE"
            ]
        );
    }

    /// GA-05: `<Cachable>` and `<PollingTime>` on every element the corpus or
    /// the standard puts them on — the register kinds (§2.8.3), a command
    /// (§2.8.8) and an enumeration (§2.8.10) — as declared, with no default
    /// filled in: the default depends on the element and is `viva-genapi`'s.
    #[test]
    fn cachable_and_polling_time_are_read_where_they_are_declared() {
        let model = parse_fragment(
            r#"<IntReg Name="IR"><Address>0x0</Address><Length>4</Length><AccessMode>RO</AccessMode><Cachable>NoCache</Cachable><PollingTime>500</PollingTime></IntReg>
            <MaskedIntReg Name="M"><Address>0x4</Address><Length>4</Length><AccessMode>RW</AccessMode><Bit>0</Bit><Cachable>WriteAround</Cachable></MaskedIntReg>
            <FloatReg Name="FR"><Address>0x8</Address><Length>4</Length><AccessMode>RW</AccessMode><PollingTime>1000</PollingTime></FloatReg>
            <StringReg Name="S"><Address>0x10</Address><Length>8</Length><AccessMode>RO</AccessMode><Cachable>WriteThrough</Cachable></StringReg>
            <Register Name="R"><Address>0x20</Address><Length>8</Length><AccessMode>RO</AccessMode><Cachable>NoCache</Cachable><PollingTime>10000</PollingTime></Register>
            <Command Name="C"><pValue>IR</pValue><CommandValue>1</CommandValue><PollingTime>5</PollingTime></Command>
            <Enumeration Name="E"><EnumEntry Name="Idle"><Value>0</Value></EnumEntry><EnumEntry Name="Active"><Value>1</Value><IsSelfClearing>Yes</IsSelfClearing></EnumEntry><pValue>IR</pValue><PollingTime>10</PollingTime></Enumeration>
            <Integer Name="Plain"><pValue>IR</pValue></Integer>"#,
        );
        assert!(model.skipped.is_empty(), "{:?}", model.skipped);
        let declared: Vec<(&str, Option<CachingMode>, Option<u64>)> = model
            .nodes
            .iter()
            .map(|node| {
                let meta = node.meta();
                (node.name(), meta.cachable, meta.polling_time_ms)
            })
            .collect();
        use CachingMode::{NoCache, WriteAround, WriteThrough};
        assert_eq!(
            declared,
            [
                ("IR", Some(NoCache), Some(500)),
                ("M", Some(WriteAround), None),
                ("FR", None, Some(1000)),
                ("S", Some(WriteThrough), None),
                ("R", Some(NoCache), Some(10000)),
                ("C", None, Some(5)),
                ("E", None, Some(10)),
                ("Plain", None, None),
            ]
        );
        let NodeDecl::Enum { entries, .. } = &model.nodes[6] else {
            panic!("an enumeration");
        };
        let clearing: Vec<(&str, bool)> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.is_self_clearing))
            .collect();
        assert_eq!(clearing, [("Idle", false), ("Active", true)]);
    }

    /// GA-05: a `<StructEntry>` is a view of its `<StructReg>`'s register and
    /// takes the struct's `<Cachable>` and `<PollingTime>` unless it declares
    /// its own — FLIR's `Power Supply Control Register` declares `NoCache` once
    /// for seven entries, Point Grey's GPIO registers per entry.
    #[test]
    fn struct_entries_take_their_registers_cachable_unless_they_declare_one() {
        let model = parse_fragment(
            r#"<StructReg Comment="power"><Address>0x30</Address><Length>4</Length><AccessMode>RW</AccessMode><Cachable>NoCache</Cachable><PollingTime>250</PollingTime>
              <StructEntry Name="Inherits"><Bit>0</Bit></StructEntry>
              <StructEntry Name="Overrides"><Bit>1</Bit><Cachable>WriteAround</Cachable><PollingTime>1000</PollingTime></StructEntry>
            </StructReg>
            <StructReg Comment="gpio"><Address>0x34</Address><Length>4</Length><AccessMode>RW</AccessMode>
              <StructEntry Name="Own"><Bit>0</Bit><Cachable>NoCache</Cachable></StructEntry>
              <StructEntry Name="Undeclared"><Bit>1</Bit></StructEntry>
            </StructReg>"#,
        );
        let declared: Vec<(&str, Option<CachingMode>, Option<u64>)> = model
            .nodes
            .iter()
            .map(|node| {
                (
                    node.name(),
                    node.meta().cachable,
                    node.meta().polling_time_ms,
                )
            })
            .collect();
        use CachingMode::{NoCache, WriteAround};
        assert_eq!(
            declared,
            [
                ("Inherits", Some(NoCache), Some(250)),
                ("Overrides", Some(WriteAround), Some(1000)),
                ("Own", Some(NoCache), None),
                ("Undeclared", None, None),
            ]
        );
    }

    /// GA-05: the standard's own example writes `<Cachable>No</Cachable>`
    /// and its prose spells the element `<Cacheable>`; a value it does not
    /// define is read as `NoCache`, which never answers with a stale value. A
    /// `<PollingTime>` that is not a number is dropped rather than the node.
    #[test]
    fn cachable_spellings_and_odd_values_read_as_no_cache() {
        let model = parse_fragment(
            r#"<IntReg Name="No"><Address>0x0</Address><Length>4</Length><Cachable>No</Cachable></IntReg>
            <IntReg Name="Prose"><Address>0x4</Address><Length>4</Length><Cacheable>WriteAround</Cacheable></IntReg>
            <IntReg Name="Odd"><Address>0x8</Address><Length>4</Length><Cachable>Sometimes</Cachable><PollingTime>soon</PollingTime></IntReg>"#,
        );
        assert!(model.skipped.is_empty(), "{:?}", model.skipped);
        let declared: Vec<(Option<CachingMode>, Option<u64>)> = model
            .nodes
            .iter()
            .map(|node| (node.meta().cachable, node.meta().polling_time_ms))
            .collect();
        use CachingMode::{NoCache, WriteAround};
        assert_eq!(
            declared,
            [
                (Some(NoCache), None),
                (Some(WriteAround), None),
                (Some(NoCache), None)
            ]
        );
    }

    /// `combine` is the most restrictive of two modes.
    #[test]
    fn caching_modes_combine_to_the_most_restrictive() {
        use CachingMode::{NoCache, WriteAround, WriteThrough};
        assert_eq!(WriteThrough.combine(WriteThrough), WriteThrough);
        assert_eq!(WriteThrough.combine(WriteAround), WriteAround);
        assert_eq!(WriteAround.combine(WriteThrough), WriteAround);
        assert_eq!(WriteAround.combine(NoCache), NoCache);
        assert_eq!(NoCache.combine(WriteThrough), NoCache);
    }

    /// GA-14: a saved configuration names the camera it came from, so a load
    /// onto another model can warn. GenICam Standard v2.1.1 §2.7: "The camera
    /// described is identified by the VendorName / ModelName pair", and
    /// `MajorVersion`/`MinorVersion`/`SubMinorVersion` version the file itself,
    /// apart from the schema.
    #[test]
    fn the_document_names_its_camera_and_its_own_version() {
        let model = parse(
            r#"<RegisterDescription ModelName="acA1600-20gm" VendorName="Basler" SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0" MajorVersion="3" MinorVersion="2" SubMinorVersion="1"><Integer Name="I"><Value>1</Value></Integer></RegisterDescription>"#,
        )
        .expect("parse");
        assert_eq!(
            model.identity,
            DocumentIdentity {
                vendor_name: "Basler".into(),
                model_name: "acA1600-20gm".into(),
                version: "3.2.1".into(),
            }
        );
        assert_eq!(model.version, "1.1.0", "the schema version is separate");
        let bare = parse_fragment(r#"<Integer Name="I"><Value>1</Value></Integer>"#);
        assert_eq!(bare.identity, DocumentIdentity::default());
    }

    /// Extract the metadata of the single node in a parsed fragment.
    fn only_meta(model: &XmlModel) -> &NodeMeta {
        match model.nodes.first().expect("one node") {
            NodeDecl::Integer { meta, .. } => meta,
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// GenICam Standard v2.1.1 §2.8.5: each `<pValueCopy>` is kept, in order,
    /// on the node's metadata, and no longer read past.
    #[test]
    fn p_value_copies_are_kept_in_order() {
        let model = parse_fragment(
            r#"<Integer Name="I"><pValue>R</pValue><pValueCopy>A</pValueCopy><pValueCopy> B </pValueCopy><pValueCopy></pValueCopy></Integer>"#,
        );
        let meta = only_meta(&model);
        assert_eq!(meta.value_copies, ["A", "B"]);
        assert!(meta.ignored.is_empty(), "{:?}", meta.ignored);
    }

    /// §2.8.5: values are written "in the order in which they are given", so
    /// the copies before the `<pValue>` are told from those after it, for
    /// every element that takes a value. The TIS DMK 33GP2000e and 33GX174
    /// give `ActionDeviceKey` its copy first.
    #[test]
    fn copies_before_the_p_value_are_counted() {
        let targets = "<pValueCopy>A</pValueCopy><pValueCopy/><pValue>R</pValue>\
                       <pValueCopy>B</pValueCopy>";
        for (tag, own) in [
            ("Integer", ""),
            ("Float", ""),
            ("Boolean", ""),
            (
                "Enumeration",
                r#"<EnumEntry Name="Off"><Value>0</Value></EnumEntry>"#,
            ),
        ] {
            let model = parse_fragment(&format!(r#"<{tag} Name="N">{own}{targets}</{tag}>"#));
            let meta = model.nodes[0].meta();
            assert_eq!(meta.value_copies, ["A", "B"], "{tag}");
            assert_eq!(meta.copies_before_value, 1, "{tag}");
            assert!(meta.ignored.is_empty(), "{tag}: {:?}", meta.ignored);
        }
        let model = parse_fragment(
            r#"<Integer Name="I"><pValueCopy>A</pValueCopy><Value>0</Value></Integer>"#,
        );
        assert_eq!(only_meta(&model).value_copies, ["A"]);
        assert_eq!(only_meta(&model).copies_before_value, 0, "no <pValue>");
    }

    /// A `<pValueCopy>` on an element whose copies are not written is
    /// recorded as read past, not lost.
    #[test]
    fn a_copy_on_a_converter_is_recorded_as_ignored() {
        let model = parse_fragment(
            r#"<Converter Name="C"><FormulaTo>FROM</FormulaTo><FormulaFrom>TO</FormulaFrom><pValue>R</pValue><pValueCopy>A</pValueCopy></Converter>"#,
        );
        let meta = model.nodes[0].meta();
        assert!(meta.value_copies.is_empty(), "{:?}", meta.value_copies);
        assert_eq!(meta.ignored, ["pValueCopy"]);
    }

    /// Regression for issue #122: The Imaging Source's DMK 33GP2000e ships its
    /// GenApi XML with a UTF-8 byte-order mark.
    ///
    /// The BOM is valid UTF-8, so nothing upstream rejected it and `parse`
    /// returned `Ok` — with every node in the document skipped, because
    /// quick-xml strips the BOM from its own view without advancing
    /// `buffer_position`, leaving each sliced element three bytes short of its
    /// closing `>`. Assert the node count *and* an empty skip list: asserting
    /// `parse(..).is_ok()` alone passed throughout the bug.
    #[test]
    fn byte_order_mark_does_not_shift_node_slices() {
        let body = r#"<Integer Name="Width"><Address>0x100</Address><Length>4</Length></Integer><Integer Name="Height"><Address>0x104</Address><Length>4</Length></Integer>"#;
        let doc = format!(
            r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="1">{body}</RegisterDescription>"#
        );
        let with_bom = format!("\u{feff}{doc}");

        let plain = parse(&doc).expect("parse without BOM");
        let bom = parse(&with_bom).expect("parse with BOM");

        assert!(
            bom.skipped.is_empty(),
            "BOM document skipped nodes: {:?}",
            bom.skipped
        );
        assert_eq!(bom.nodes.len(), plain.nodes.len());
        assert_eq!(bom.version, plain.version);
    }

    /// The same document, through the offset-free scan `viva-camctl` and the
    /// `fetch_xml` example use first. This half always worked — which is why
    /// issue #122 reported 291 top-level features listed correctly and then
    /// every node failing. Pin it so the two entry points cannot diverge again.
    #[test]
    fn byte_order_mark_does_not_disturb_the_minimal_scan() {
        let doc = r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="1"><Category Name="Root"><pFeature>Width</pFeature></Category></RegisterDescription>"#;
        let with_bom = format!("\u{feff}{doc}");

        let info = parse_into_minimal_nodes(&with_bom).expect("minimal scan with BOM");
        assert_eq!(info.schema_version.as_deref(), Some("1.1.1"));
        assert_eq!(info.top_level_features, vec!["Root".to_string()]);
    }

    /// A BOM in a document that also carries multi-byte text.
    ///
    /// The three-byte shift lands on ASCII markup for any XML we have seen, so
    /// this is not a second failure mode — it is the same one, checked on
    /// content where a wrong slice would corrupt text rather than only truncate
    /// a tag. The `xml.get(..)` guard in [`parse`] is defensive on top of that:
    /// no document in the corpus reaches a non-character-boundary index, and it
    /// exists so that if one ever does the cost is one skipped feature instead
    /// of a panic in the middle of a camera connect.
    #[test]
    fn byte_order_mark_before_multibyte_text_keeps_the_text_intact() {
        let doc = r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="1"><Integer Name="Gain"><Address>0x100</Address><Length>4</Length><ToolTip>Verstärkung in dB — Meßwert</ToolTip></Integer></RegisterDescription>"#;
        let with_bom = format!("\u{feff}{doc}");

        let model = parse(&with_bom).expect("parse with BOM and multi-byte text");
        assert!(model.skipped.is_empty(), "skipped: {:?}", model.skipped);
        assert_eq!(
            only_meta(&model).tooltip.as_deref(),
            Some("Verstärkung in dB — Meßwert")
        );
    }

    /// Regression for issue #45: a FLIR BFS-PGE camera failed to open because a
    /// CDATA section in a text element was run through XML unescaping, where the
    /// literal `&` it legally contains has no `;` to terminate it.
    #[test]
    fn cdata_text_is_taken_literally() {
        let model = parse_fragment(
            r#"<Integer Name="Gain">
                 <Address>0x100</Address>
                 <ToolTip><![CDATA[Gain in dB & raw units, 0 < x < 10]]></ToolTip>
               </Integer>"#,
        );
        assert_eq!(
            only_meta(&model).tooltip.as_deref(),
            Some("Gain in dB & raw units, 0 < x < 10")
        );
    }

    /// Non-conformant vendor XML with a lone `&` must not stop the document from
    /// loading — a cosmetic tooltip is never worth failing a camera connect over.
    #[test]
    fn dangling_ampersand_is_kept_verbatim() {
        let model = parse_fragment(
            r#"<Integer Name="Gain">
                 <Address>0x100</Address>
                 <ToolTip>Exposure & gain</ToolTip>
               </Integer>"#,
        );
        assert_eq!(
            only_meta(&model).tooltip.as_deref(),
            Some("Exposure & gain")
        );
    }

    /// Comments are markup, not text: they are dropped, and a `&` inside one is
    /// not an entity reference.
    #[test]
    fn comments_inside_text_elements_are_dropped() {
        let model = parse_fragment(
            r#"<Integer Name="Gain">
                 <Address>0x100</Address>
                 <Description>Analog <!-- R&D note --> gain</Description>
               </Integer>"#,
        );
        assert_eq!(
            only_meta(&model).description.as_deref(),
            Some("Analog  gain")
        );
    }

    /// Entity references still resolve, and the whitespace around them survives
    /// even though the reader splits character data at each reference.
    #[test]
    fn entity_references_resolve_and_preserve_spacing() {
        let model = parse_fragment(
            r#"<Integer Name="Gain">
                 <Address>0x100</Address>
                 <ToolTip>A &amp; B &lt; C &gt; D &quot;E&quot; &apos;F&apos;</ToolTip>
               </Integer>"#,
        );
        assert_eq!(
            only_meta(&model).tooltip.as_deref(),
            Some(r#"A & B < C > D "E" 'F'"#)
        );
    }

    /// Numeric character references, both hexadecimal and decimal.
    #[test]
    fn character_references_resolve() {
        let model = parse_fragment(
            r#"<Integer Name="Gain">
                 <Address>0x100</Address>
                 <ToolTip>&#x2014; dash &#8212;</ToolTip>
               </Integer>"#,
        );
        assert_eq!(only_meta(&model).tooltip.as_deref(), Some("— dash —"));
    }

    /// GenICam declares no DTD, so an entity we cannot resolve is kept as written
    /// rather than failing the document.
    #[test]
    fn unknown_entity_is_kept_as_written() {
        let model = parse_fragment(
            r#"<Integer Name="Gain">
                 <Address>0x100</Address>
                 <ToolTip>copyright &copy; vendor</ToolTip>
               </Integer>"#,
        );
        assert_eq!(
            only_meta(&model).tooltip.as_deref(),
            Some("copyright &copy; vendor")
        );
    }

    /// SwissKnife formulas escape their bitwise/comparison operators; the parsed
    /// expression must contain the operators, not the entities.
    #[test]
    fn swissknife_formula_entities_resolve_to_operators() {
        let model = parse_fragment(
            r#"<IntSwissKnife Name="GainMask">
                 <pVariable Name="RAW">Gain</pVariable>
                 <Formula>(RAW &amp; 0xFF) &lt; 16</Formula>
               </IntSwissKnife>"#,
        );
        match model.nodes.first().expect("one node") {
            NodeDecl::SwissKnife(node) => assert_eq!(node.expr, "(RAW & 0xFF) < 16"),
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// A SwissKnife whose formula is constant needs no `<pVariable>`. Rejecting
    /// these blocked a Hikrobot MV-CS050-10GC on `PixelDynamicRangeMin_Value`
    /// (reported in #35) and appears in the standard's own conformance document.
    #[test]
    fn swissknife_without_variables_is_accepted() {
        let model = parse_fragment(
            r#"<IntSwissKnife Name="PixelDynamicRangeMin_Value">
                 <Formula>0x1234</Formula>
               </IntSwissKnife>"#,
        );
        match model.nodes.first().expect("one node") {
            NodeDecl::SwissKnife(node) => {
                assert_eq!(node.expr, "0x1234");
                assert!(node.variables.is_empty());
            }
            other => panic!("unexpected node: {other:?}"),
        }
    }

    /// `<AccessMode>` values beyond the standard's three spellings appear in
    /// third-party documents; an odd one must not cost the whole camera.
    #[test]
    fn access_mode_accepts_aliases_and_defaults_unknown_to_rw() {
        assert_eq!(AccessMode::parse("R").unwrap(), AccessMode::RO);
        assert_eq!(AccessMode::parse("W").unwrap(), AccessMode::WO);
        assert_eq!(AccessMode::parse("WR").unwrap(), AccessMode::RW);
        assert_eq!(AccessMode::parse(" ro ").unwrap(), AccessMode::RO);
        // A ceiling caps and never grants (backlog GA-23).
        assert_eq!(
            AccessMode::RW.capped_by(Some(AccessMode::RO)),
            Some(AccessMode::RO)
        );
        assert_eq!(
            AccessMode::RO.capped_by(Some(AccessMode::RW)),
            Some(AccessMode::RO)
        );
        assert_eq!(AccessMode::RW.capped_by(None), Some(AccessMode::RW));
        assert_eq!(AccessMode::RO.capped_by(Some(AccessMode::WO)), None);
        // An access we cannot read is not one we write (backlog GA-26).
        assert_eq!(AccessMode::parse("Bogus").unwrap(), AccessMode::RO);
    }

    /// A node we cannot parse costs that one feature, not the whole document —
    /// and the reader stays in step, so nodes after it still load.
    #[test]
    fn unparsable_node_is_skipped_not_fatal() {
        let model = parse_fragment(
            r#"<Integer Name="Before">
                 <Address>0x100</Address>
                 <Length>4</Length>
               </Integer>
               <Integer Name="Broken">
                 <Address>0xZZZZ</Address>
                 <Length>4</Length>
               </Integer>
               <Integer Name="After">
                 <Address>0x200</Address>
                 <Length>4</Length>
               </Integer>"#,
        );

        let names: Vec<&str> = model
            .nodes
            .iter()
            .map(|node| match node {
                NodeDecl::Integer { name, .. } => name.as_str(),
                other => panic!("unexpected node: {other:?}"),
            })
            .collect();
        assert_eq!(names, ["Before", "After"]);

        assert_eq!(model.skipped.len(), 1);
        let skipped = &model.skipped[0];
        assert_eq!(skipped.tag, "Integer");
        assert_eq!(skipped.name.as_deref(), Some("Broken"));
        assert!(
            skipped.error.contains("is not a hexadecimal integer"),
            "unexpected error: {}",
            skipped.error
        );
    }

    /// Isolation must survive a node whose failure happens before the parser has
    /// consumed any children — the outer reader is positioned by the caller, not
    /// by how far the node parser got.
    #[test]
    fn node_missing_required_name_is_skipped() {
        let model = parse_fragment(
            r#"<Integer>
                 <Address>0x100</Address>
               </Integer>
               <Integer Name="Good">
                 <Address>0x200</Address>
                 <Length>4</Length>
               </Integer>"#,
        );
        assert_eq!(model.nodes.len(), 1);
        assert_eq!(model.skipped.len(), 1);
        assert_eq!(model.skipped[0].name, None);
    }

    /// A clean document reports nothing skipped.
    #[test]
    fn clean_document_skips_nothing() {
        let model = parse(FIXTURE).expect("parse fixture");
        assert!(model.skipped.is_empty());
    }

    /// The `<pInvalidator>` list of any node kind that can carry one.
    fn invalidators_of(decl: &NodeDecl) -> &[String] {
        match decl {
            NodeDecl::Integer { invalidators, .. } | NodeDecl::Float { invalidators, .. } => {
                invalidators
            }
            NodeDecl::String(decl) => &decl.invalidators,
            NodeDecl::Register(decl) => &decl.invalidators,
            other => panic!("{} carries no invalidators", other.kind()),
        }
    }

    /// GA-24: a register may name any number of invalidators — FLIR declares
    /// up to nineteen on one node — and each must survive, in order.
    #[test]
    fn int_reg_keeps_every_invalidator_in_order() {
        let model = parse_fragment(
            r#"<IntReg Name="ExposureTime_Val">
                 <Address>0x100</Address>
                 <Length>4</Length>
                 <pInvalidator>ExposureAuto_Val</pInvalidator>
                 <pInvalidator> UserSetLoad_Val </pInvalidator>
               </IntReg>"#,
        );
        assert_eq!(
            invalidators_of(&model.nodes[0]),
            ["ExposureAuto_Val", "UserSetLoad_Val"]
        );
    }

    #[test]
    fn masked_int_float_string_and_register_nodes_carry_invalidators() {
        let model = parse_fragment(
            r#"<MaskedIntReg Name="Bits">
                 <Address>0x100</Address><Length>4</Length><Bit>0</Bit>
                 <pInvalidator>A</pInvalidator>
               </MaskedIntReg>
               <FloatReg Name="Exposure">
                 <Address>0x200</Address><Length>8</Length>
                 <pInvalidator>B</pInvalidator>
               </FloatReg>
               <StringReg Name="Model">
                 <Address>0x300</Address><Length>16</Length>
                 <pInvalidator>C</pInvalidator>
               </StringReg>
               <Register Name="Raw">
                 <Address>0x400</Address><Length>16</Length>
                 <pInvalidator>D</pInvalidator>
               </Register>"#,
        );
        assert!(model.skipped.is_empty(), "{:?}", model.skipped);
        let lists: Vec<&[String]> = model.nodes.iter().map(invalidators_of).collect();
        assert_eq!(lists, [["A"], ["B"], ["C"], ["D"]]);
    }

    /// Declared once on the `<StructReg>`, the invalidator applies to every
    /// entry: each is a view of the same register.
    #[test]
    fn struct_reg_invalidator_lands_on_every_entry() {
        let model = parse_fragment(
            r#"<StructReg Comment="Inquiry">
                 <Address>0x100</Address>
                 <Length>4</Length>
                 <pInvalidator>UserSetLoad_Val</pInvalidator>
                 <StructEntry Name="First"><Bit>0</Bit></StructEntry>
                 <StructEntry Name="Second"><Bit>1</Bit></StructEntry>
               </StructReg>"#,
        );
        assert_eq!(model.nodes.len(), 2);
        for node in &model.nodes {
            assert_eq!(
                invalidators_of(node),
                ["UserSetLoad_Val"],
                "{}",
                node.name()
            );
        }
    }

    /// An empty reference must not become an edge from a node named "".
    #[test]
    fn empty_invalidator_is_ignored() {
        let model = parse_fragment(
            r#"<IntReg Name="Reg">
                 <Address>0x100</Address>
                 <Length>4</Length>
                 <pInvalidator></pInvalidator>
                 <pInvalidator>   </pInvalidator>
                 <pInvalidator/>
               </IntReg>"#,
        );
        assert!(model.skipped.is_empty(), "{:?}", model.skipped);
        assert!(invalidators_of(&model.nodes[0]).is_empty());
    }

    /// GA-12: `<pPort>` is read on every register-backed node, and `<Port>`
    /// declarations say what each port reads. Shapes from the corpus: FLIR's
    /// chunk and event ports, Baumer's negative chunk address, Basler's
    /// `<MaskedIntReg>` on a chunk port, scanCONTROL's `<Register>` and
    /// `<StringReg>` on chunk ports.
    #[test]
    fn ports_and_the_registers_on_them() {
        let model = parse(
            r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
                 <Port Name="Device"/>
                 <Port Name="TimestampPort"><ChunkID>0508000E</ChunkID></Port>
                 <Port Name="EventExposureEndPort" NameSpace="Custom">
                   <ToolTip>Exposure end</ToolTip><EventID>9C43</EventID>
                 </Port>
                 <IntReg Name="Ts"><Address>0x0</Address><Length>8</Length><pPort>TimestampPort</pPort></IntReg>
                 <MaskedIntReg Name="Masked"><Address>0x4</Address><Length>4</Length><pPort>TimestampPort</pPort><LSB>7</LSB><MSB>0</MSB></MaskedIntReg>
                 <FloatReg Name="Exposure"><Address>0x0</Address><Length>4</Length><pPort>TimestampPort</pPort></FloatReg>
                 <StringReg Name="Message"><Address>0x20</Address><Length>32</Length><pPort>EventExposureEndPort</pPort></StringReg>
                 <Register Name="Results"><Address>0x0</Address><Length>104</Length><pPort>TimestampPort</pPort></Register>
                 <IntReg Name="Length"><Address>-4</Address><Length>4</Length><pPort>TimestampPort</pPort></IntReg>
                 <StructReg Comment="Status">
                   <Address>0x8</Address><Length>4</Length><pPort>EventExposureEndPort</pPort>
                   <StructEntry Name="Flag"><Bit>0</Bit></StructEntry>
                 </StructReg>
                 <IntReg Name="OnDevice"><Address>0x100</Address><Length>4</Length></IntReg>
               </RegisterDescription>"#,
        )
        .expect("parse");
        assert!(model.skipped.is_empty(), "{:?}", model.skipped);
        assert_eq!(
            model.ports,
            vec![
                PortDecl {
                    name: "Device".into(),
                    kind: PortKind::Device,
                    ignored: Vec::new(),
                },
                PortDecl {
                    name: "TimestampPort".into(),
                    kind: PortKind::Chunk {
                        chunk_id: 0x0508_000E
                    },
                    ignored: Vec::new(),
                },
                PortDecl {
                    name: "EventExposureEndPort".into(),
                    kind: PortKind::Event { event_id: 0x9C43 },
                    // A port is not a feature: its documentation has nowhere
                    // to go, and is recorded as read past.
                    ignored: vec!["ToolTip".into()],
                },
            ]
        );
        let port_of = |name: &str| -> Option<String> {
            let node = model.nodes.iter().find(|n| n.name() == name).expect(name);
            let addressing = match node {
                NodeDecl::Integer { addressing, .. } | NodeDecl::Float { addressing, .. } => {
                    addressing.clone().expect("addressed")
                }
                NodeDecl::String(decl) => decl.addressing.clone().expect("a StringReg"),
                NodeDecl::Register(decl) => decl.addressing.clone(),
                other => panic!("unexpected {other:?}"),
            };
            addressing.port().map(str::to_string)
        };
        for name in ["Ts", "Masked", "Exposure", "Results", "Length"] {
            assert_eq!(port_of(name).as_deref(), Some("TimestampPort"), "{name}");
        }
        for name in ["Message", "Flag"] {
            assert_eq!(
                port_of(name).as_deref(),
                Some("EventExposureEndPort"),
                "{name}"
            );
        }
        assert_eq!(port_of("OnDevice"), None);
        match model.nodes.iter().find(|n| n.name() == "Length") {
            Some(NodeDecl::Integer {
                addressing: Some(Addressing::Sum { terms, .. }),
                ..
            }) => assert_eq!(terms, &[AddressTerm::Fixed(-4)]),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// What a port cannot be is recorded, not guessed: a `<pChunkID>` (no
    /// corpus document uses one) and a port claiming to be both kinds.
    #[test]
    fn unsupported_ports_are_skipped_and_say_why() {
        let model = parse(
            r#"<RegisterDescription>
                 <Port Name="Indirect"><pChunkID>ChunkIdNode</pChunkID></Port>
                 <Port Name="Both"><ChunkID>1</ChunkID><EventID>2</EventID></Port>
                 <Port Name="NotHex"><ChunkID>xyz</ChunkID></Port>
               </RegisterDescription>"#,
        )
        .expect("parse");
        assert!(model.ports.is_empty(), "{:?}", model.ports);
        let reasons: Vec<(&str, &str)> = model
            .skipped
            .iter()
            .map(|s| (s.name.as_deref().unwrap_or(""), s.error.as_str()))
            .collect();
        assert_eq!(reasons.len(), 3, "{reasons:?}");
        assert!(reasons[0].0 == "Indirect" && reasons[0].1.contains("<pChunkID>"));
        assert!(reasons[1].0 == "Both" && reasons[1].1.contains("both"));
        assert!(reasons[2].0 == "NotHex" && reasons[2].1.contains("hexadecimal"));
    }

    /// GenICam Standard v2.1.1 §2.8.5, issue #210: on an `<Integer>`,
    /// `<pIndex>` selects a `<pValueIndexed>` or `<ValueIndexed>` entry, else
    /// the default. It is no address term: read as one, Basler's `d_90`
    /// addressed bootstrap register 0x000C.
    #[test]
    fn an_integer_p_index_selects_an_indexed_value() {
        let model = parse_fragment(
            r#"<Integer Name="d_90">
                 <pIndex>d_88</pIndex>
                 <pValueIndexed Index="3">d_257</pValueIndexed>
                 <ValueIndexed Index="0x4">7</ValueIndexed>
                 <pValueDefault>d_1049</pValueDefault>
               </Integer>"#,
        );
        assert!(model.skipped.is_empty(), "{:?}", model.skipped);
        assert!(model.ignored().is_empty(), "{:?}", model.ignored());
        let NodeDecl::Integer {
            addressing,
            indexed: Some(indexed),
            ..
        } = &model.nodes[0]
        else {
            panic!("not an indexed integer: {:?}", model.nodes[0]);
        };
        assert!(addressing.is_none(), "{addressing:?}");
        assert_eq!(indexed.index, "d_88");
        assert_eq!(
            indexed.entries,
            [
                IndexedEntry {
                    index: 3,
                    value: IndexedSrc::FromNode("d_257".into())
                },
                IndexedEntry {
                    index: 4,
                    value: IndexedSrc::Literal(7)
                },
            ]
        );
        assert_eq!(indexed.default, Some(IndexedSrc::FromNode("d_1049".into())));
        assert_eq!(indexed.referenced_nodes(), ["d_88", "d_257", "d_1049"]);
    }

    /// The same on a `<Float>`, as `aravis_genicam.xml`'s `FloatTable`; and
    /// a `<Float>`'s own `<Value>` (backlog GA-49).
    #[test]
    fn a_float_reads_indexed_values_and_a_constant_value() {
        let model = parse_fragment(
            r#"<Float Name="FloatTable">
                 <pIndex>FloatTableSelector</pIndex>
                 <ValueIndexed Index="10">100.1</ValueIndexed>
                 <ValueDefault>600.6</ValueDefault>
               </Float>
               <Float Name="GainDbPerRawStep"><Value>1e-1</Value></Float>"#,
        );
        assert!(model.ignored().is_empty(), "{:?}", model.ignored());
        let NodeDecl::Float {
            indexed: Some(indexed),
            addressing: None,
            ..
        } = &model.nodes[0]
        else {
            panic!("not an indexed float: {:?}", model.nodes[0]);
        };
        assert_eq!(indexed.index, "FloatTableSelector");
        assert_eq!(indexed.entries[0].value, IndexedSrc::Literal(100.1));
        assert_eq!(indexed.default, Some(IndexedSrc::Literal(600.6)));
        assert!(matches!(
            model.nodes[1],
            NodeDecl::Float {
                value: Some(0.1),
                ..
            }
        ));
    }

    /// A register's `<pIndex>` is an address term, as is an `<Integer>`'s
    /// when the `<Integer>` declares an address of its own and no indexed
    /// value — a form hand-written documents use.
    #[test]
    fn a_p_index_beside_an_address_stays_an_address_term() {
        let model = parse_fragment(
            r#"<IntReg Name="Reg">
                 <pIndex Offset="4">Sel</pIndex>
                 <Address>0x100</Address><Length>4</Length>
               </IntReg>
               <Integer Name="Lenient">
                 <Address>0x200</Address>
                 <pIndex Offset="64">Sel</pIndex>
                 <Length>4</Length>
               </Integer>"#,
        );
        for node in &model.nodes {
            let NodeDecl::Integer {
                addressing: Some(Addressing::Sum { terms, .. }),
                indexed: None,
                ..
            } = node
            else {
                panic!("not a register: {node:?}");
            };
            assert!(
                terms
                    .iter()
                    .any(|term| matches!(term, AddressTerm::Index { node, .. } if node == "Sel")),
                "{terms:?}"
            );
        }
    }

    /// Indexed values with nothing to index them by: the node is skipped and
    /// says why, rather than read from a register it does not have.
    #[test]
    fn indexed_values_without_p_index_are_refused() {
        let model = parse_fragment(
            r#"<Integer Name="Orphan"><ValueIndexed Index="1">5</ValueIndexed></Integer>"#,
        );
        assert!(model.nodes.is_empty(), "{:?}", model.nodes);
        assert!(
            model.skipped[0].error.contains("<pIndex>"),
            "{:?}",
            model.skipped
        );
    }

    /// A `<StructEntry>`'s own `<pInvalidator>`s join the `<StructReg>`'s:
    /// the Basler a2A4096-44g5m's `d_1664` names its sibling bits this way.
    #[test]
    fn struct_entry_invalidators_join_the_struct_regs() {
        let model = parse_fragment(
            r#"<StructReg Comment="d_1664">
                 <Address>0x10007de8</Address><Length>4</Length>
                 <pInvalidator>Shared</pInvalidator>
                 <StructEntry Name="d_1664_0">
                   <pInvalidator>d_1664</pInvalidator>
                   <pInvalidator>Shared</pInvalidator>
                   <Bit>31</Bit>
                 </StructEntry>
                 <StructEntry Name="d_1664_1"><Bit>30</Bit></StructEntry>
               </StructReg>"#,
        );
        assert!(model.ignored().is_empty(), "{:?}", model.ignored());
        let lists: Vec<&[String]> = model.nodes.iter().map(invalidators_of).collect();
        assert_eq!(lists, [&["Shared", "d_1664"][..], &["Shared"][..]]);
    }

    /// A hex address keeps its bit pattern: device addresses above 2^31 stay
    /// positive, and a full-width pattern is the negative number it spells.
    #[test]
    fn addresses_parse_signed() {
        assert_eq!(util::parse_address("-4").expect("dec"), -4);
        assert_eq!(util::parse_address("0xFFFFF0F0").expect("hex"), 0xFFFF_F0F0);
        assert_eq!(util::parse_address("0xFFFFFFFFFFFFFFFC").expect("hex"), -4);
        assert!(util::parse_address("-0x4").is_err());
    }
}
