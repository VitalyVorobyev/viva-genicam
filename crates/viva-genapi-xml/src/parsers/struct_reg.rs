//! Parser for `<StructReg>` elements that contain `<StructEntry>` children.
//!
//! Each `StructEntry` becomes a separate `NodeDecl::Integer` sharing the same
//! register address but with unique bitfield metadata. The shared parts —
//! address terms, length, access mode, byte order, sign — are declared once on
//! the `<StructReg>` and inherited; an entry may override the access mode and
//! sign for its own bits, and may declare its own `<pIsImplemented>`,
//! `<pIsAvailable>` and `<pIsLocked>`, each overriding the register's.

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use super::{
    NodeMetaBuilder, TAG_CACHABLE, TAG_CACHEABLE, TAG_P_ADDRESS, TAG_P_INDEX, TAG_POLLING_TIME,
    handle_invalidator_start, handle_predicate_start, index_offset, parse_polling_time,
};
use crate::util::{
    attribute_value, attribute_value_required, parse_address, parse_u64, read_text_start,
    skip_element,
};
use crate::{
    AccessMode, AddressTerm, Addressing, BitField, ByteOrder, CachingMode, NodeDecl, PredicateRefs,
    Sign, XmlError,
};

/// Parse a `<StructReg>` element, producing one `NodeDecl::Integer` per `<StructEntry>`.
pub(crate) fn parse_struct_reg(
    reader: &mut Reader<&[u8]>,
    start: BytesStart<'_>,
) -> Result<Vec<NodeDecl>, XmlError> {
    // Address terms sum, exactly as they do for a plain register. Point Grey
    // and Hikrobot both write `<Address>` alongside `<pAddress>` here, so
    // keeping only one of them puts every inquiry bit in the document at the
    // wrong address — 860 of them on the camera in issue #35.
    let mut terms: Vec<AddressTerm> = Vec::new();
    let mut port: Option<String> = None;
    let mut length: u32 = 4;
    let mut access = AccessMode::RW;
    let mut byte_order = ByteOrder::Little;
    let mut sign = Sign::default();
    let mut invalidators = Vec::new();
    // Declared once for the register every entry views; an entry may declare
    // its own (Point Grey's GPIO registers do).
    let mut cachable: Option<CachingMode> = None;
    let mut polling_time_ms: Option<u64> = None;
    // "From each <StructEntry> element one MaskedInt node is created which
    // gets [...] all its sub-elements, plus all elements from the StructReg
    // node which are not present already in the <StructEntry> element"
    // (GenICam Standard v2.1.1 §2.8.6): its visibility, tooltip, ...
    let mut shared_meta = NodeMetaBuilder::default();
    // Likewise `<pIsImplemented>`, `<pIsAvailable>` and `<pIsLocked>`: what
    // the register declares applies to every entry that declares no such
    // element of its own.
    let mut shared_predicates = PredicateRefs::default();
    let mut entries = Vec::new();
    let node_name = start.name().as_ref().to_string();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => match e.name().as_ref() {
                "Address" => {
                    let text = read_text_start(reader, e)?;
                    terms.push(AddressTerm::Fixed(parse_address(&text)?));
                }
                // Every entry shares the struct's port, as it shares its
                // address.
                "pPort" => {
                    let text = read_text_start(reader, e)?;
                    let target = text.trim();
                    if !target.is_empty() {
                        port = Some(target.to_string());
                    }
                }
                TAG_P_ADDRESS => {
                    let text = read_text_start(reader, e)?;
                    let target = text.trim();
                    if !target.is_empty() {
                        terms.push(AddressTerm::Node(target.to_string()));
                    }
                }
                TAG_P_INDEX => {
                    let offset = index_offset(e)?;
                    let text = read_text_start(reader, e)?;
                    let target = text.trim();
                    if !target.is_empty() {
                        terms.push(AddressTerm::Index {
                            node: target.to_string(),
                            offset,
                        });
                    }
                }
                // Declared as a node by `embedded_knives`; here, its term.
                super::TAG_INT_SWISS_KNIFE => {
                    terms.push(AddressTerm::Node(super::embedded_knife_name(e)?));
                    skip_element(reader, e.name().as_ref())?;
                }
                "Length" => {
                    let text = read_text_start(reader, e)?;
                    length = parse_u64(&text)? as u32;
                }
                "AccessMode" => {
                    let text = read_text_start(reader, e)?;
                    access = AccessMode::parse(&text)?;
                }
                "Sign" => {
                    let text = read_text_start(reader, e)?;
                    if let Some(parsed) = Sign::parse(&text) {
                        sign = parsed;
                    }
                }
                "Endianness" | "Endianess" => {
                    let text = read_text_start(reader, e)?;
                    if let Some(order) = ByteOrder::parse(&text) {
                        byte_order = order;
                    }
                }
                TAG_CACHABLE | TAG_CACHEABLE => {
                    let text = read_text_start(reader, e)?;
                    cachable = Some(CachingMode::parse(&text));
                }
                TAG_POLLING_TIME => {
                    let text = read_text_start(reader, e)?;
                    polling_time_ms = parse_polling_time(&text);
                }
                "StructEntry" => {
                    let entry = parse_struct_entry(reader, e.clone(), byte_order)?;
                    entries.push(entry);
                }
                _ => {
                    if !handle_invalidator_start(reader, e, &mut invalidators)?
                        && !handle_predicate_start(reader, e, &mut shared_predicates)?
                        && !shared_meta.handle_start(reader, e)?
                    {
                        // Inherited by every entry, as what it does read is.
                        shared_meta.ignore(reader, e, None)?;
                    }
                }
            },
            Ok(Event::Empty(ref e)) => match e.name().as_ref() {
                TAG_P_ADDRESS => {
                    if let Some(value) = attribute_value(e, "Name")? {
                        let trimmed = value.trim();
                        if !trimmed.is_empty() {
                            terms.push(AddressTerm::Node(trimmed.to_string()));
                        }
                    }
                }
                TAG_P_INDEX => {
                    if let Some(value) = attribute_value(e, "Name")? {
                        let trimmed = value.trim();
                        if !trimmed.is_empty() {
                            terms.push(AddressTerm::Index {
                                node: trimmed.to_string(),
                                offset: index_offset(e)?,
                            });
                        }
                    }
                }
                _ => shared_meta.ignore_empty(e),
            },
            Ok(Event::End(ref e)) if e.name().as_ref() == node_name.as_str() => break,
            Ok(Event::Eof) => {
                return Err(XmlError::invalid(
                    "<StructReg>",
                    "ends before its closing tag",
                ));
            }
            Err(err) => return Err(XmlError::malformed(err)),
            _ => {}
        }
        buf.clear();
    }

    if terms.is_empty() {
        // Defaulting to address 0 here would produce a nodemap full of
        // registers that read the wrong memory and never say so.
        return Err(XmlError::missing(
            "<StructReg>",
            "<Address>, <pAddress>, <IntSwissKnife> or <pIndex>",
        ));
    }
    let addressing = Addressing::Sum {
        terms,
        len: length,
        port,
        p_length: None,
    };

    // Convert each StructEntry into a NodeDecl::Integer with shared addressing.
    let nodes = entries
        .into_iter()
        .map(|entry| {
            let entry_sign = entry.sign.unwrap_or(sign);
            let (min, max) = bitfield_range(entry.bitfield.bit_length, entry_sign);
            let mut meta = entry.meta;
            meta.inherit(&shared_meta);
            let mut meta = meta.build();
            meta.cachable = meta.cachable.or(cachable);
            meta.polling_time_ms = meta.polling_time_ms.or(polling_time_ms);
            let mut entry_invalidators = invalidators.clone();
            for provider in entry.invalidators {
                if !entry_invalidators.contains(&provider) {
                    entry_invalidators.push(provider);
                }
            }
            let predicates = PredicateRefs {
                p_is_implemented: entry
                    .predicates
                    .p_is_implemented
                    .or_else(|| shared_predicates.p_is_implemented.clone()),
                p_is_available: entry
                    .predicates
                    .p_is_available
                    .or_else(|| shared_predicates.p_is_available.clone()),
                p_is_locked: entry
                    .predicates
                    .p_is_locked
                    .or_else(|| shared_predicates.p_is_locked.clone()),
            };
            NodeDecl::Integer {
                name: entry.name,
                meta,
                addressing: Some(addressing.clone()),
                len: length,
                access: entry.access.unwrap_or(access),
                min: Some(min),
                max: Some(max),
                inc: None,
                unit: None,
                byte_order: entry.bitfield.byte_order,
                bitfield: Some(entry.bitfield),
                sign: entry_sign,
                selected: Vec::new(),
                pvalue: None,
                p_max: None,
                p_min: None,
                p_inc: None,
                value: None,
                indexed: None,
                predicates,
                // Declared once on the `<StructReg>`, so every entry — each a
                // view of the same register — goes stale together; and on an
                // entry, for that entry alone (Basler's a2A4096-44g5m names
                // its sibling bits this way).
                invalidators: entry_invalidators,
            }
        })
        .collect();

    Ok(nodes)
}

/// Value range a bitfield of `bits` can hold.
///
/// Declaring the true range rather than the full `i64` span matters: a
/// one-bit entry that claims a minimum of `i64::MIN` looks like a signed
/// field, and reading it then sign-extends a set bit to `-1`.
fn bitfield_range(bits: u16, sign: Sign) -> (i64, i64) {
    let bits = bits.clamp(1, 64) as u32;
    if sign.is_signed() {
        if bits == 1 {
            // A single signed bit can only be 0 or -1.
            return (-1, 0);
        }
        let magnitude = 1i64 << (bits - 1);
        (-magnitude, magnitude - 1)
    } else if bits >= 63 {
        (0, i64::MAX)
    } else {
        (0, (1i64 << bits) - 1)
    }
}

struct StructEntryData {
    name: String,
    bitfield: BitField,
    /// `<AccessMode>` declared on the entry, overriding the `<StructReg>` one.
    access: Option<AccessMode>,
    /// `<Sign>` declared on the entry, overriding the `<StructReg>` one.
    sign: Option<Sign>,
    /// The entry's own metadata: a `<StructEntry>` is a node of its own, with
    /// a tooltip, a visibility and `<Streamable>` (GenICam Standard v2.1.1 §3.2).
    meta: NodeMetaBuilder,
    /// `<pIsImplemented>`, `<pIsAvailable>` and `<pIsLocked>` declared on the
    /// entry, each overriding the `<StructReg>`'s.
    predicates: PredicateRefs,
    /// `<pInvalidator>`s declared on the entry, after the `<StructReg>`'s.
    invalidators: Vec<String>,
}

fn parse_struct_entry(
    reader: &mut Reader<&[u8]>,
    start: BytesStart<'_>,
    default_byte_order: ByteOrder,
) -> Result<StructEntryData, XmlError> {
    let name = attribute_value_required(&start, "Name")?;
    let mut lsb: Option<u16> = None;
    let mut msb: Option<u16> = None;
    let mut bit: Option<u16> = None;
    let mut access: Option<AccessMode> = None;
    let mut sign: Option<Sign> = None;
    let mut byte_order = default_byte_order;
    let mut meta = NodeMetaBuilder::default();
    let mut predicates = PredicateRefs::default();
    let mut invalidators = Vec::new();
    let node_name = start.name().as_ref().to_string();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => match e.name().as_ref() {
                "LSB" | "Lsb" => {
                    let text = read_text_start(reader, e)?;
                    lsb = Some(parse_u64(&text)? as u16);
                }
                "MSB" | "Msb" => {
                    let text = read_text_start(reader, e)?;
                    msb = Some(parse_u64(&text)? as u16);
                }
                "Bit" => {
                    let text = read_text_start(reader, e)?;
                    bit = Some(parse_u64(&text)? as u16);
                }
                "AccessMode" => {
                    let text = read_text_start(reader, e)?;
                    access = Some(AccessMode::parse(&text)?);
                }
                "Sign" => {
                    let text = read_text_start(reader, e)?;
                    sign = Sign::parse(&text);
                }
                "Endianness" | "Endianess" => {
                    let text = read_text_start(reader, e)?;
                    if let Some(order) = ByteOrder::parse(&text) {
                        byte_order = order;
                    }
                }
                _ => {
                    if !handle_invalidator_start(reader, e, &mut invalidators)?
                        && !handle_predicate_start(reader, e, &mut predicates)?
                    {
                        meta.handle_or_ignore(reader, e)?;
                    }
                }
            },
            Ok(Event::Empty(ref e)) => meta.ignore_empty(e),
            Ok(Event::End(ref e)) if e.name().as_ref() == node_name.as_str() => break,
            Ok(Event::Eof) => {
                return Err(XmlError::invalid(&name, "ends before its closing tag"));
            }
            Err(err) => return Err(XmlError::malformed(err)),
            _ => {}
        }
        buf.clear();
    }

    let bitfield = if let Some(single) = bit {
        BitField {
            bit_offset: single,
            bit_length: 1,
            byte_order,
        }
    } else if let (Some(l), Some(m)) = (lsb, msb) {
        let (low, high) = if l <= m { (l, m) } else { (m, l) };
        BitField {
            bit_offset: low,
            bit_length: high - low + 1,
            byte_order,
        }
    } else {
        return Err(XmlError::missing(&name, "<LSB> and <MSB>, or <Bit>"));
    };

    Ok(StructEntryData {
        name,
        bitfield,
        access,
        sign,
        meta,
        predicates,
        invalidators,
    })
}
