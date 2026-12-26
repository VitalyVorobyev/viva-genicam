//! Node type definitions for the GenApi node system.

use std::cell::RefCell;
use std::collections::HashMap;

use viva_genapi_xml::{
    AccessMode, Addressing, BitField, ByteOrder, CommandValueSrc, EnumEntryDecl, FloatEncoding,
    IndexedValue, Sign, Slope,
};
use viva_genapi_xml::{NodeMeta, PredicateRefs, Representation, SkOutput, Visibility};

use crate::swissknife::{AstNode, Value, VarAttr};

/// Node kinds supported by the Tier-1 subset.
#[derive(Debug)]
#[non_exhaustive]
pub enum Node {
    /// Signed integer feature stored in a fixed-width register block.
    Integer(IntegerNode),
    /// Floating point feature with optional scale/offset conversion.
    Float(FloatNode),
    /// Enumeration feature mapping integers to symbolic names.
    Enum(EnumNode),
    /// Boolean feature represented as an integer register.
    Boolean(BooleanNode),
    /// Command feature triggering a device-side action when written.
    Command(CommandNode),
    /// Category organising related features.
    Category(CategoryNode),
    /// SwissKnife expression producing a computed value.
    SwissKnife(SkNode),
    /// Converter transforming raw values to/from float values via formulas.
    Converter(ConverterNode),
    /// IntConverter transforming raw values to/from integer values via formulas.
    IntConverter(IntConverterNode),
    /// A string feature: a `<StringReg>`, or a `<String>` holding a value or
    /// delegating through `<pValue>`.
    String(StringNode),
    /// Raw byte-array register access.
    Register(RegisterNode),
}

impl Node {
    /// Return the GenICam node type name (e.g. "Integer", "Float", "Enumeration").
    pub fn kind_name(&self) -> &'static str {
        match self {
            Node::Integer(_) => "Integer",
            Node::Float(_) => "Float",
            Node::Enum(_) => "Enumeration",
            Node::Boolean(_) => "Boolean",
            Node::Command(_) => "Command",
            Node::Category(_) => "Category",
            Node::SwissKnife(_) => "SwissKnife",
            Node::Converter(_) => "Converter",
            Node::IntConverter(_) => "IntConverter",
            Node::String(_) => "StringReg",
            Node::Register(_) => "Register",
        }
    }

    /// Return the access mode of the node, if applicable.
    ///
    /// A converter declares none; it is as writable as its `<pValue>`, which
    /// the node alone cannot see, so it reports `RO` here. Ask
    /// [`NodeMap::declared_access_mode`](crate::NodeMap::declared_access_mode)
    /// for the inherited mode.
    pub fn access_mode(&self) -> Option<viva_genapi_xml::AccessMode> {
        match self {
            Node::Integer(n) => Some(n.access),
            Node::Float(n) => Some(n.access),
            Node::Enum(n) => Some(n.access),
            Node::Boolean(n) => Some(n.access),
            Node::Command(_) => Some(viva_genapi_xml::AccessMode::WO),
            Node::Category(_) => None,
            Node::SwissKnife(_) => Some(viva_genapi_xml::AccessMode::RO),
            Node::Converter(_) => Some(viva_genapi_xml::AccessMode::RO),
            Node::IntConverter(_) => Some(viva_genapi_xml::AccessMode::RO),
            Node::String(n) => Some(n.access),
            Node::Register(n) => Some(n.access),
        }
    }

    /// Return the node name.
    pub fn name(&self) -> &str {
        match self {
            Node::Integer(n) => &n.name,
            Node::Float(n) => &n.name,
            Node::Enum(n) => &n.name,
            Node::Boolean(n) => &n.name,
            Node::Command(n) => &n.name,
            Node::Category(n) => &n.name,
            Node::SwissKnife(n) => &n.name,
            Node::Converter(n) => &n.name,
            Node::IntConverter(n) => &n.name,
            Node::String(n) => &n.name,
            Node::Register(n) => &n.name,
        }
    }

    /// Return the shared metadata for this node.
    pub fn meta(&self) -> &NodeMeta {
        match self {
            Node::Integer(n) => &n.meta,
            Node::Float(n) => &n.meta,
            Node::Enum(n) => &n.meta,
            Node::Boolean(n) => &n.meta,
            Node::Command(n) => &n.meta,
            Node::Category(n) => &n.meta,
            Node::SwissKnife(n) => &n.meta,
            Node::Converter(n) => &n.meta,
            Node::IntConverter(n) => &n.meta,
            Node::String(n) => &n.meta,
            Node::Register(n) => &n.meta,
        }
    }

    /// `<pSelected>`: the features this node selects, when it is a selector
    /// (GenICam Standard v2.1.1 §2.8.4). Empty otherwise.
    pub fn selected(&self) -> &[String] {
        match self {
            Node::Integer(n) => &n.selected,
            Node::Enum(n) => &n.selected,
            _ => &[],
        }
    }

    /// Return the visibility level of this node.
    pub fn visibility(&self) -> Visibility {
        self.meta().visibility
    }

    /// Return the description of this node, if any.
    pub fn description(&self) -> Option<&str> {
        self.meta().description.as_deref()
    }

    /// Return the tooltip of this node, if any.
    pub fn tooltip(&self) -> Option<&str> {
        self.meta().tooltip.as_deref()
    }

    /// Return the display name of this node, if any.
    pub fn display_name(&self) -> Option<&str> {
        self.meta().display_name.as_deref()
    }

    /// Return the recommended representation for this node, if any.
    pub fn representation(&self) -> Option<Representation> {
        self.meta().representation
    }

    /// `<Unit>`: the engineering unit an Integer, Float, Converter or
    /// IntConverter declares, such as `"us"`.
    pub fn unit(&self) -> Option<&str> {
        match self {
            Node::Integer(n) => n.unit.as_deref(),
            Node::Float(n) => n.unit.as_deref(),
            Node::Converter(n) => n.unit.as_deref(),
            Node::IntConverter(n) => n.unit.as_deref(),
            _ => None,
        }
    }

    /// `<Min>` as the XML declares it, typed as the node is: an Integer's is
    /// [`Value::Int`], a Float's [`Value::Float`]. A bound given through
    /// `<pMin>`, or by the node `<pValue>` delegates to, is the device's to
    /// say: read it with [`NodeMap::feature_state`](crate::NodeMap::feature_state).
    pub fn min(&self) -> Option<Value> {
        match self {
            Node::Integer(n) => n.min.map(Value::Int),
            Node::Float(n) => n.min.map(Value::Float),
            _ => None,
        }
    }

    /// `<Max>` as the XML declares it; see [`Node::min`].
    pub fn max(&self) -> Option<Value> {
        match self {
            Node::Integer(n) => n.max.map(Value::Int),
            Node::Float(n) => n.max.map(Value::Float),
            _ => None,
        }
    }

    /// `<Inc>` as the XML declares it; see [`Node::min`]. A Float's increment
    /// is reported but not verified on writing (GenICam Standard v2.1.1
    /// §2.8.9).
    pub fn inc(&self) -> Option<Value> {
        match self {
            Node::Integer(n) => n.inc.map(Value::Int),
            Node::Float(n) => n.inc.map(Value::Float),
            _ => None,
        }
    }

    /// Return the predicate references (`pIsImplemented`, `pIsAvailable`,
    /// `pIsLocked`) declared on this node.
    pub fn predicates(&self) -> &PredicateRefs {
        match self {
            Node::Integer(n) => &n.predicates,
            Node::Float(n) => &n.predicates,
            Node::Enum(n) => &n.predicates,
            Node::Boolean(n) => &n.predicates,
            Node::Command(n) => &n.predicates,
            Node::Category(n) => &n.predicates,
            Node::SwissKnife(n) => &n.predicates,
            Node::Converter(n) => &n.predicates,
            Node::IntConverter(n) => &n.predicates,
            Node::String(n) => &n.predicates,
            Node::Register(n) => &n.predicates,
        }
    }

    pub(crate) fn invalidate_cache(&self) {
        match self {
            Node::Integer(node) => {
                node.cache.replace(None);
                node.raw_cache.replace(None);
            }
            Node::Float(node) => {
                node.cache.replace(None);
            }
            Node::Enum(node) => node.invalidate(),
            Node::Boolean(node) => {
                node.cache.replace(None);
                node.raw_cache.replace(None);
            }
            Node::SwissKnife(node) => {
                node.cache.replace(None);
            }
            Node::Converter(node) => {
                node.cache.replace(None);
            }
            Node::IntConverter(node) => {
                node.cache.replace(None);
            }
            Node::String(node) => {
                node.cache.replace(None);
            }
            Node::Register(node) => {
                node.cache.replace(None);
            }
            Node::Command(_) | Node::Category(_) => {}
        }
    }
}

/// Integer feature metadata extracted from the XML description.
#[derive(Debug)]
pub struct IntegerNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Register addressing (absent when delegated via `pvalue`); resolve it
    /// with [`NodeMap::register_address`](crate::NodeMap::register_address).
    pub(crate) addressing: Option<Addressing>,
    /// Nominal register length in bytes; `0` when a `<pLength>` node gives
    /// it, which is read at each access.
    pub len: u32,
    /// Declared access rights.
    pub access: AccessMode,
    /// `<Min>`, when declared. The bound in force — which `<pMin>` and the
    /// `<pValue>` target also decide — is what
    /// [`NodeMap::feature_state`](crate::NodeMap::feature_state) reports.
    pub min: Option<i64>,
    /// `<Max>`, when declared.
    pub max: Option<i64>,
    /// `<Inc>`, when declared.
    pub inc: Option<i64>,
    /// Optional engineering unit such as "us".
    pub unit: Option<String>,
    /// Optional bitfield metadata restricting active bits.
    pub bitfield: Option<BitField>,
    /// Whether the register payload is signed. GenICam defaults to unsigned.
    pub sign: Sign,
    /// Byte order of the register payload. GenICam defaults to big-endian.
    pub byte_order: ByteOrder,
    /// `<pSelected>`: the features this node selects.
    pub selected: Vec<String>,
    /// Node providing the value (delegates read/write).
    pub pvalue: Option<String>,
    /// Node providing the dynamic maximum.
    pub p_max: Option<String>,
    /// Node providing the dynamic minimum.
    pub p_min: Option<String>,
    /// Node providing the dynamic increment.
    pub p_inc: Option<String>,
    /// `<Value>`: the start value of a "floating" integer, one with no
    /// register behind it (GenICam Standard v2.1.1 §2.8.5).
    pub value: Option<i64>,
    /// A value picked from a table by an index node (§2.8.5).
    pub(crate) indexed: Option<Indexed<i64>>,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
    pub(crate) cache: RefCell<Option<i64>>,
    pub(crate) raw_cache: RefCell<Option<Vec<u8>>>,
    /// What was last written to a floating integer. Its state, not a cache of
    /// the device's: invalidation leaves it alone.
    pub(crate) floating: RefCell<Option<i64>>,
}

/// Floating point feature metadata.
#[derive(Debug)]
pub struct FloatNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Register addressing (absent when delegated via `pvalue`); resolve it
    /// with [`NodeMap::register_address`](crate::NodeMap::register_address).
    pub(crate) addressing: Option<Addressing>,
    /// Declared access rights.
    pub access: AccessMode,
    /// `<Min>`, when declared. The bound in force is what
    /// [`NodeMap::feature_state`](crate::NodeMap::feature_state) reports.
    pub min: Option<f64>,
    /// `<Max>`, when declared.
    pub max: Option<f64>,
    /// Optional engineering unit such as "us".
    pub unit: Option<String>,
    /// Optional rational scale `(numerator, denominator)` applied to the raw value.
    pub scale: Option<(i64, i64)>,
    /// Optional offset added after scaling.
    pub offset: Option<f64>,
    /// Node providing the value (delegates read/write).
    pub pvalue: Option<String>,
    /// Node providing the dynamic minimum.
    pub p_min: Option<String>,
    /// Node providing the dynamic maximum.
    pub p_max: Option<String>,
    /// `<Inc>`, when declared: reported, not verified on writing (GenICam
    /// Standard v2.1.1 §2.8.9).
    pub inc: Option<f64>,
    /// Node providing the dynamic increment.
    pub p_inc: Option<String>,
    /// `<Value>`: the start value of a floating `<Float>`, one with no
    /// register behind it (GenICam Standard v2.1.1 §2.8.9).
    pub value: Option<f64>,
    /// A value picked from a table by an index node (§2.8.9).
    pub(crate) indexed: Option<Indexed<f64>>,
    /// How the register payload is encoded (IEEE 754 or scaled integer).
    pub encoding: FloatEncoding,
    /// Byte order of the register payload.
    pub byte_order: ByteOrder,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
    pub(crate) cache: RefCell<Option<f64>>,
    /// What was last written to a floating `<Float>`. Its state, not a cache
    /// of the device's: invalidation leaves it alone.
    pub(crate) floating: RefCell<Option<f64>>,
}

/// An indexed `<Integer>` or `<Float>`'s table, and what was written to the
/// constants in it.
#[derive(Debug)]
pub(crate) struct Indexed<T> {
    pub(crate) table: IndexedValue<T>,
    /// A constant written, by the index of its entry, or `None` for the
    /// default. Each constant is floating, as a `<Value>` is: the host's
    /// state, which invalidation leaves alone.
    pub(crate) written: RefCell<HashMap<Option<i64>, T>>,
}

impl<T> Indexed<T> {
    pub(crate) fn new(table: IndexedValue<T>) -> Self {
        Self {
            table,
            written: RefCell::new(HashMap::new()),
        }
    }
}

/// Enumeration feature metadata and mapping tables.
#[derive(Debug)]
pub struct EnumNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Register addressing (absent when delegated via `pvalue`); resolve it
    /// with [`NodeMap::register_address`](crate::NodeMap::register_address).
    pub(crate) addressing: Option<Addressing>,
    /// Declared access rights.
    pub access: AccessMode,
    /// Node providing the integer value (delegates register read/write).
    pub pvalue: Option<String>,
    /// The entries, in document order.
    pub entries: Vec<EnumEntryDecl>,
    /// The entry selected when nothing else says.
    pub default: Option<String>,
    /// `<pSelected>`: the features this enumeration selects.
    pub selected: Vec<String>,
    /// The nodes the entries' `<pValue>`s read.
    pub providers: Vec<String>,
    /// `<Value>`: the start value of an enumeration with no register behind
    /// it — a selector the host keeps, as AVT's `GainSelector` is.
    pub value: Option<i64>,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
    pub(crate) value_cache: RefCell<Option<String>>,
    pub(crate) mapping_cache: RefCell<Option<EnumMapping>>,
    /// The entry value last written to a floating enumeration. Its state,
    /// not a cache of the device's: invalidation leaves it alone.
    pub(crate) floating: RefCell<Option<i64>>,
}

#[derive(Debug, Clone)]
pub(crate) struct EnumMapping {
    pub by_value: HashMap<i64, String>,
    pub by_name: HashMap<String, i64>,
}

impl EnumNode {
    pub(crate) fn invalidate(&self) {
        self.value_cache.replace(None);
        self.mapping_cache.replace(None);
    }
}

/// Boolean feature metadata.
#[derive(Debug)]
pub struct BooleanNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Register addressing (absent when delegated via `pvalue`); resolve it
    /// with [`NodeMap::register_address`](crate::NodeMap::register_address).
    pub(crate) addressing: Option<Addressing>,
    /// Register length in bytes.
    pub len: u32,
    /// Declared access rights.
    pub access: AccessMode,
    /// Optional bitfield (absent for pValue-backed booleans).
    pub bitfield: Option<BitField>,
    /// Node providing the value (delegates read/write).
    pub pvalue: Option<String>,
    /// On value for pValue-backed booleans.
    pub on_value: Option<i64>,
    /// Off value for pValue-backed booleans.
    pub off_value: Option<i64>,
    /// `<Value>`: the start value of a boolean with no register behind it,
    /// compared with `on_value` — a variable the host sets, as AVT's
    /// `TLParamsLocked` is.
    pub value: Option<i64>,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
    pub(crate) cache: RefCell<Option<bool>>,
    pub(crate) raw_cache: RefCell<Option<Vec<u8>>>,
    /// What was last written to a floating boolean, as its raw value. Its
    /// state, not a cache of the device's: invalidation leaves it alone.
    pub(crate) floating: RefCell<Option<i64>>,
}

/// One variable a formula reads: the identifier it appears as, the node
/// behind it, and which property of that node it denotes.
///
/// A plain `<pVariable Name="V1">Gain</pVariable>` becomes
/// `{ name: "V1", provider: "Gain", attr: Value }`. `V1.Max` in the formula
/// adds `{ name: "V1.Max", provider: "Gain", attr: Max }`, and so does a
/// declaration spelled `<pVariable Name="V1.Max">Gain</pVariable>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormulaVar {
    /// Identifier as written in the formula.
    pub name: String,
    /// Node the `<pVariable>` points at.
    pub provider: String,
    /// Property of `provider` the identifier reads.
    pub attr: VarAttr,
}

/// SwissKnife node evaluating an arithmetic expression referencing other nodes.
///
/// `<IntSwissKnife>` (`output` = [`SkOutput::Integer`]) evaluates in integer
/// arithmetic, where `/` truncates and 64-bit values stay exact;
/// `<SwissKnife>` evaluates in floating point.
#[derive(Debug)]
pub struct SkNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Desired output type as declared in the XML.
    pub output: SkOutput,
    /// Parsed expression AST.
    pub ast: AstNode,
    /// The variables the formula reads, qualified ones included.
    pub vars: Vec<FormulaVar>,
    /// Predicate refs gating implementation / availability.
    pub predicates: PredicateRefs,
    /// Cached value alongside the generation it was computed in.
    pub(crate) cache: RefCell<Option<(Value, u64)>>,
}

/// Command feature metadata.
#[derive(Debug)]
pub struct CommandNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Fixed register address (absent when delegated via `pvalue`).
    pub address: Option<u64>,
    /// Register length in bytes.
    pub len: u32,
    /// Node providing the command register.
    pub pvalue: Option<String>,
    /// The value executing the command writes: `<CommandValue>`, or the
    /// node `<pCommandValue>` names, read when the command executes.
    pub command_value: CommandValueSrc,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
}

/// Category node describing child feature names.
#[derive(Debug)]
pub struct CategoryNode {
    /// Unique category name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// The features and categories it contains, in document order.
    pub children: Vec<String>,
    /// Predicate refs gating implementation / availability.
    pub predicates: PredicateRefs,
}

/// Converter node transforming a raw register value to/from a float feature
/// value via two formulas.
///
/// The GenICam direction names read backwards at first glance, and getting
/// them the wrong way round is silent — the identity converter behaves the
/// same either way. They are named after the *target* of the conversion:
///
/// - `<FormulaFrom>` converts **from the raw value to the feature value** and
///   is what a **read** evaluates. Its `TO` variable is bound to `p_value`.
/// - `<FormulaTo>` converts **from the feature value to the raw value** and is
///   what a **write** evaluates. Its `FROM` variable is bound to the incoming
///   value and `OLD`, where declared, to the current raw value.
#[derive(Debug)]
pub struct ConverterNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Name of the node providing the raw register value.
    pub p_value: String,
    /// Parsed `<FormulaTo>`: feature value → raw value, evaluated on write.
    pub ast_to: AstNode,
    /// Parsed `<FormulaFrom>`: raw value → feature value, evaluated on read.
    pub ast_from: AstNode,
    /// Variable mappings for `<FormulaTo>` (the write direction).
    pub vars_to: Vec<FormulaVar>,
    /// Variable mappings for `<FormulaFrom>` (the read direction).
    pub vars_from: Vec<FormulaVar>,
    /// Optional engineering unit.
    pub unit: Option<String>,
    /// Desired output type.
    pub output: SkOutput,
    /// `<Slope>`: how the value moves with the raw one, which decides how
    /// the raw bounds map onto this node's.
    pub slope: Slope,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
    /// Cached user-facing value alongside the generation it was computed in.
    pub(crate) cache: RefCell<Option<(Value, u64)>>,
}

/// IntConverter node transforming a raw register value to/from an integer
/// feature value via two formulas.
///
/// Same direction convention as [`ConverterNode`], evaluated in integer
/// arithmetic.
#[derive(Debug)]
pub struct IntConverterNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Name of the node providing the raw register value.
    pub p_value: String,
    /// Parsed `<FormulaTo>`: feature value → raw value, evaluated on write.
    pub ast_to: AstNode,
    /// Parsed `<FormulaFrom>`: raw value → feature value, evaluated on read.
    pub ast_from: AstNode,
    /// Variable mappings for `<FormulaTo>` (the write direction).
    pub vars_to: Vec<FormulaVar>,
    /// Variable mappings for `<FormulaFrom>` (the read direction).
    pub vars_from: Vec<FormulaVar>,
    /// Optional engineering unit.
    pub unit: Option<String>,
    /// `<Slope>`: how the value moves with the raw one.
    pub slope: Slope,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
    /// Cached user-facing value alongside the generation it was computed in.
    pub(crate) cache: RefCell<Option<(i64, u64)>>,
}

/// A string feature: a `<StringReg>`, which reads a register, or a
/// `<String>`, which holds a value or reads and writes the node its
/// `<pValue>` names (GenICam Standard v2.1.1 §2.8.11, §2.8.12).
#[derive(Debug)]
pub struct StringNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// A `<StringReg>`'s register; `None` for a `<String>`.
    pub(crate) addressing: Option<Addressing>,
    /// `<pValue>`: the node a `<String>` delegates to.
    pub(crate) pvalue: Option<String>,
    /// `<Value>`: a floating `<String>`'s start value.
    pub(crate) value: Option<String>,
    /// What was last written to a floating `<String>`.
    pub(crate) floating: RefCell<Option<String>>,
    /// Declared access rights.
    pub access: AccessMode,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
    /// Cached string value alongside the generation it was computed in.
    pub(crate) cache: RefCell<Option<(String, u64)>>,
}

/// `<Register>` node: raw byte-array access to a register block.
///
/// The base register type — an address, a byte count, and no interpretation of
/// the bytes. `StringNode` is this plus UTF-8/NUL decoding.
#[derive(Debug)]
pub struct RegisterNode {
    /// Unique feature name.
    pub name: String,
    /// Shared metadata (visibility, description, tooltip, etc.).
    pub meta: NodeMeta,
    /// Register addressing metadata, including the block length.
    pub(crate) addressing: Addressing,
    /// Declared access rights.
    pub access: AccessMode,
    /// Predicate refs gating implementation / availability / lock state.
    pub predicates: PredicateRefs,
    /// Cached payload alongside the generation it was read in.
    pub(crate) cache: RefCell<Option<(Vec<u8>, u64)>>,
}

impl StringNode {
    /// Declared length of a `<StringReg>` in bytes: the longest string it
    /// holds, its terminating NUL included. `None` for a `<String>`, which
    /// has no register, and `Some(0)` for a register whose length is read
    /// from a `<pLength>` node.
    pub fn declared_len(&self) -> Option<u32> {
        self.addressing.as_ref().map(Addressing::byte_len)
    }

    /// The `<pPort>` the register's address is relative to; `None` means the
    /// device, or a `<String>`, which has no register.
    pub fn port(&self) -> Option<&str> {
        self.addressing.as_ref().and_then(Addressing::port)
    }

    /// The node a `<String>` reads and writes through, if it delegates.
    pub fn pvalue(&self) -> Option<&str> {
        self.pvalue.as_deref()
    }

    /// The `<pLength>` node a `<StringReg>`'s length is read from, if any.
    pub fn length_node(&self) -> Option<&str> {
        self.addressing.as_ref().and_then(Addressing::length_node)
    }
}

impl RegisterNode {
    /// Declared length of the register block in bytes; `0` when a
    /// `<pLength>` node gives it ([`RegisterNode::length_node`]).
    ///
    /// This exists so a consumer can report a register's size without naming
    /// `Addressing`, which is not re-exported (backlog `API-02`).
    pub fn declared_len(&self) -> u32 {
        self.addressing.byte_len()
    }

    /// The `<pPort>` the register's address is relative to; `None` means the
    /// device.
    pub fn port(&self) -> Option<&str> {
        self.addressing.port()
    }

    /// The `<pLength>` node the length is read from at runtime, if any.
    pub fn length_node(&self) -> Option<&str> {
        self.addressing.length_node()
    }
}

/// The addressing of a register-backed node, if it has its own.
pub(crate) fn node_addressing(node: &Node) -> Option<&Addressing> {
    match node {
        Node::Integer(n) => n.addressing.as_ref(),
        Node::Float(n) => n.addressing.as_ref(),
        Node::Enum(n) => n.addressing.as_ref(),
        Node::Boolean(n) => n.addressing.as_ref(),
        Node::String(n) => n.addressing.as_ref(),
        Node::Register(n) => Some(&n.addressing),
        _ => None,
    }
}
