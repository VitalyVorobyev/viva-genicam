//! What a feature write sends and what a feature reports: command values,
//! limits and selectors.
//!
//! Every fixture here is a cut-down copy of a shape the vendor corpus ships,
//! with the document cited, and every expectation is a literal derived from the
//! XML in the test, never from the code under test. The GenICam Standard
//! v2.1.1 sections each test pins are named in its comment.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use viva_genapi::swissknife::EvalError;
use viva_genapi::{AccessMode, FeatureValue, GenApiError, NodeMap, RegisterIo, ValueRange};

/// Register memory that records every write in order. A read of an address
/// nothing wrote returns zeros, as an idle device register would.
#[derive(Default)]
struct MemIo {
    regs: RefCell<HashMap<u64, Vec<u8>>>,
    writes: RefCell<Vec<(u64, Vec<u8>)>>,
    reads: RefCell<Vec<u64>>,
    /// The address whose writes the device refuses.
    refused: Cell<Option<u64>>,
    /// The address whose reads the device refuses.
    unreadable: Cell<Option<u64>>,
}

impl MemIo {
    fn with(regs: &[(u64, Vec<u8>)]) -> Self {
        let io = Self::default();
        for (addr, bytes) in regs {
            io.regs.borrow_mut().insert(*addr, bytes.clone());
        }
        io
    }

    /// Change a register the way the device would, without a write being
    /// recorded.
    fn device_sets(&self, addr: u64, bytes: &[u8]) {
        self.regs.borrow_mut().insert(addr, bytes.to_vec());
    }

    fn writes(&self) -> Vec<(u64, Vec<u8>)> {
        self.writes.borrow().clone()
    }

    fn reads_of(&self, addr: u64) -> usize {
        self.reads.borrow().iter().filter(|a| **a == addr).count()
    }

    fn writes_to(&self, addr: u64) -> Vec<Vec<u8>> {
        self.writes
            .borrow()
            .iter()
            .filter(|(a, _)| *a == addr)
            .map(|(_, bytes)| bytes.clone())
            .collect()
    }
}

impl RegisterIo for MemIo {
    fn read(&self, addr: u64, len: usize) -> Result<Vec<u8>, GenApiError> {
        self.reads.borrow_mut().push(addr);
        if self.unreadable.get() == Some(addr) {
            return Err(GenApiError::io("the device refused the read"));
        }
        Ok(self
            .regs
            .borrow()
            .get(&addr)
            .cloned()
            .unwrap_or_else(|| vec![0; len]))
    }

    fn write(&self, addr: u64, data: &[u8]) -> Result<(), GenApiError> {
        if self.refused.get() == Some(addr) {
            return Err(GenApiError::io("the device refused the write"));
        }
        self.regs.borrow_mut().insert(addr, data.to_vec());
        self.writes.borrow_mut().push((addr, data.to_vec()));
        Ok(())
    }
}

fn nodemap(xml: &str) -> NodeMap {
    let model = viva_genapi_xml::parse(xml).expect("parse");
    NodeMap::try_from_xml(model).expect("build nodemap")
}

fn be32(value: u32) -> Vec<u8> {
    value.to_be_bytes().to_vec()
}

// ── Commands ────────────────────────────────────────────────────────────────

/// The Hikrobot MV-CS050-10GC user-set block
/// (`Hikrobot_MV-CS050-10GC.xml:23033-23101`), addresses shortened: the
/// command's value is the selected user set's index, read through an
/// `<IntSwissKnife>` over the selector register, and saving is unavailable
/// while `Default` is selected.
const USER_SET_XML: &str = r#"
    <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
        <Enumeration Name="UserSetSelector">
            <pSelected>UserSetSave</pSelected>
            <EnumEntry Name="Default"><Value>0</Value></EnumEntry>
            <EnumEntry Name="UserSet1"><Value>1</Value></EnumEntry>
            <EnumEntry Name="UserSet2"><Value>2</Value></EnumEntry>
            <pValue>UserSetSelector_Reg</pValue>
        </Enumeration>
        <IntReg Name="UserSetSelector_Reg">
            <Address>0x1000</Address><Length>4</Length><AccessMode>RW</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
        <Command Name="UserSetSave">
            <pIsAvailable>IsDefaultSet</pIsAvailable>
            <ImposedAccessMode>WO</ImposedAccessMode>
            <pValue>UserSetSave_Reg</pValue>
            <pCommandValue>UserSetSave_CmdValueFao</pCommandValue>
        </Command>
        <IntSwissKnife Name="UserSetSave_CmdValueFao">
            <pVariable Name="VALUE">UserSetSelector_Reg</pVariable>
            <Formula>VALUE</Formula>
        </IntSwissKnife>
        <IntSwissKnife Name="IsDefaultSet">
            <pVariable Name="VAL">UserSetSelector_Reg</pVariable>
            <Formula>(VAL = 0)? 0:1</Formula>
        </IntSwissKnife>
        <IntReg Name="UserSetSave_Reg">
            <Address>0x1004</Address><Length>4</Length><AccessMode>WO</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
    </RegisterDescription>
"#;

/// GA-35. GenICam Standard v2.1.1 §2.8.8: "The CommandValue can
/// alternatively also be taken from pCommandValue." With `UserSet2`
/// selected, saving must write 2 — the value of `UserSetSave_CmdValueFao` —
/// and not a constant 1, which saves into a different user set.
#[test]
fn a_command_writes_the_value_its_p_command_value_names() {
    let mut nodemap = nodemap(USER_SET_XML);
    let io = MemIo::default();
    nodemap
        .set_enum("UserSetSelector", "UserSet2", &io)
        .expect("select UserSet2");
    nodemap.exec_command("UserSetSave", &io).expect("save");
    assert_eq!(io.writes_to(0x1004), [be32(2)]);
}

/// GA-35: the command value is read when the command runs, so selecting a
/// different user set afterwards changes what the next save writes.
#[test]
fn a_command_value_follows_its_node_between_executions() {
    let mut nodemap = nodemap(USER_SET_XML);
    let io = MemIo::default();
    nodemap
        .set_enum("UserSetSelector", "UserSet1", &io)
        .expect("select UserSet1");
    nodemap.exec_command("UserSetSave", &io).expect("save 1");
    nodemap
        .set_enum("UserSetSelector", "UserSet2", &io)
        .expect("select UserSet2");
    nodemap.exec_command("UserSetSave", &io).expect("save 2");
    assert_eq!(io.writes_to(0x1004), [be32(1), be32(2)]);
}

/// GA-35: the node a command takes its value from is one of its
/// dependencies, so the graph a viewer walks names it.
#[test]
fn the_p_command_value_node_is_a_dependency_of_the_command() {
    let nodemap = nodemap(USER_SET_XML);
    assert!(
        nodemap
            .dependents("UserSetSave_CmdValueFao")
            .contains(&"UserSetSave".to_string()),
        "{:?}",
        nodemap.dependents("UserSetSave_CmdValueFao")
    );
}

/// GA-35. §2.8.8 gives a command its value through `<CommandValue>` or
/// `<pCommandValue>`, and §3.2's table of defaults has no entry for either:
/// there is no value to fall back on. All 490 commands in the vendor corpus
/// declare one. A command declaring neither is refused rather than executed
/// with an invented 1.
#[test]
fn a_command_without_a_value_is_refused() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Command Name="NoValue">
                <pValue>NoValueReg</pValue>
            </Command>
            <IntReg Name="NoValueReg">
                <Address>0x2000</Address><Length>4</Length><AccessMode>WO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::default();
    assert!(nodemap.exec_command("NoValue", &io).is_err());
    assert!(io.writes().is_empty(), "{:?}", io.writes());
    let skipped = nodemap.skipped();
    assert!(
        skipped.iter().any(|s| s.name.as_deref() == Some("NoValue")
            && s.error.contains("CommandValue")
            && s.error.contains("pCommandValue")),
        "{skipped:?}"
    );
}

/// GA-10. A command's own `<pIsAvailable>` gates it: Hikrobot's
/// `UserSetSave` is unavailable while `Default` is selected
/// (`Hikrobot_MV-CS050-10GC.xml:23039`), and executing it then must not reach
/// the register. Only the target register's guards were checked before.
#[test]
fn a_pvalue_command_honours_its_own_availability() {
    let mut nodemap = nodemap(USER_SET_XML);
    let io = MemIo::default();
    let err = nodemap
        .exec_command("UserSetSave", &io)
        .expect_err("Default is selected");
    assert!(matches!(err, GenApiError::Unavailable(_)), "{err:?}");
    assert!(io.writes_to(0x1004).is_empty(), "{:?}", io.writes());
}

/// GA-10: a command's own `<pIsLocked>` refuses it, on the `<pValue>` path.
#[test]
fn a_pvalue_command_honours_its_own_lock() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Command Name="TriggerSoftware">
                <pIsLocked>TriggerLocked</pIsLocked>
                <pValue>TriggerSoftwareReg</pValue>
                <CommandValue>1</CommandValue>
            </Command>
            <IntReg Name="TriggerSoftwareReg">
                <Address>0x2000</Address><Length>4</Length><AccessMode>WO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="TriggerLocked">
                <Address>0x2004</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::with(&[(0x2004, be32(1))]);
    let err = nodemap
        .exec_command("TriggerSoftware", &io)
        .expect_err("locked");
    assert!(
        matches!(err, GenApiError::Locked { ref locked_by, .. } if locked_by == "TriggerLocked"),
        "{err:?}"
    );
    assert!(io.writes().is_empty(), "{:?}", io.writes());

    // Negative control: unlocked, the same command writes its value.
    io.device_sets(0x2004, &be32(0));
    let mut nodemap = self::nodemap(XML);
    nodemap
        .exec_command("TriggerSoftware", &io)
        .expect("unlocked");
    assert_eq!(io.writes_to(0x2000), [be32(1)]);
}

/// GA-10: the direct-address command — a `<Command>` with its own
/// `<Address>`, which this crate accepts although no corpus document uses it —
/// goes through the same guards as the `<pValue>` one.
#[test]
fn a_direct_address_command_honours_its_own_availability() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Command Name="Reset">
                <pIsAvailable>ResetAvailable</pIsAvailable>
                <Address>0x3000</Address>
                <Length>4</Length>
                <CommandValue>1</CommandValue>
            </Command>
            <IntReg Name="ResetAvailable">
                <Address>0x3004</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::default();
    let err = nodemap.exec_command("Reset", &io).expect_err("unavailable");
    assert!(matches!(err, GenApiError::Unavailable(_)), "{err:?}");
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

// ── Command completion ──────────────────────────────────────────────────────

/// A self-clearing command: its register reads back the command value until
/// the device has finished, then clears. Basler's `UserSetLoad` reaches an
/// `RW` register this way (`Basler_acA1600_20gm.xml`, `UserSetLoad_CtrlValueFao`),
/// as 213 of the 490 corpus command targets are `RW`.
const SELF_CLEARING_XML: &str = r#"
    <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
        <Command Name="UserSetLoad">
            <pValue>UserSetLoadReg</pValue>
            <CommandValue>1</CommandValue>
        </Command>
        <IntReg Name="UserSetLoadReg">
            <Address>0x4000</Address><Length>4</Length><AccessMode>RW</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
        <Float Name="ExposureTime">
            <pValue>ExposureTimeReg</pValue>
        </Float>
        <FloatReg Name="ExposureTimeReg">
            <Address>0x4008</Address><Length>8</Length><AccessMode>RW</AccessMode>
            <Endianess>BigEndian</Endianess>
            <pInvalidator>UserSetLoadReg</pInvalidator>
        </FloatReg>
        <Command Name="TriggerSoftware">
            <pValue>TriggerSoftwareReg</pValue>
            <CommandValue>1</CommandValue>
        </Command>
        <IntReg Name="TriggerSoftwareReg">
            <Address>0x4010</Address><Length>4</Length><AccessMode>WO</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
        <Command Name="UserSetSave">
            <ImposedAccessMode>WO</ImposedAccessMode>
            <pValue>UserSetSaveReg</pValue>
            <CommandValue>1</CommandValue>
        </Command>
        <IntReg Name="UserSetSaveReg">
            <Address>0x4014</Address><Length>4</Length><AccessMode>RW</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
    </RegisterDescription>
"#;

/// GA-36. §2.8.8: "IsDone reads the value back and returns false as long as
/// return value equals the command value", and "always read[s] the device
/// register regardless of the state of the caches" — the write just cached
/// the command value, so answering from the cache would never finish.
#[test]
fn is_done_reads_the_register_until_it_no_longer_holds_the_command_value() {
    let mut nodemap = nodemap(SELF_CLEARING_XML);
    let io = MemIo::default();
    nodemap.exec_command("UserSetLoad", &io).expect("execute");
    assert!(!nodemap.is_done("UserSetLoad", &io).expect("running"));
    assert!(!nodemap.is_done("UserSetLoad", &io).expect("still running"));
    io.device_sets(0x4000, &be32(0));
    assert!(nodemap.is_done("UserSetLoad", &io).expect("finished"));
    assert_eq!(io.reads_of(0x4000), 3, "every IsDone reads the device");
}

/// GA-36: "If the node is WriteOnly IsDone always returns true" — whether
/// the register says so or the command imposes it (Hikrobot's `UserSetSave`,
/// `Hikrobot_MV-CS050-10GC.xml:23040`). Nothing is read: the device refuses
/// to read a write-only register.
#[test]
fn a_write_only_command_is_done_at_once() {
    let mut nodemap = nodemap(SELF_CLEARING_XML);
    let io = MemIo::default();
    for (name, addr) in [("TriggerSoftware", 0x4010), ("UserSetSave", 0x4014)] {
        nodemap.exec_command(name, &io).expect(name);
        assert!(nodemap.is_done(name, &io).expect(name), "{name}");
        assert_eq!(io.reads_of(addr), 0, "{name}");
    }
}

/// GA-36: "The state of other nodes can depend on the completion of the
/// Command". A feature read while the command ran must be read again once it
/// has finished, not answered from what was cached mid-way.
#[test]
fn completion_refreshes_what_depends_on_the_command() {
    let mut nodemap = nodemap(SELF_CLEARING_XML);
    let io = MemIo::with(&[(0x4008, 20000.0f64.to_be_bytes().to_vec())]);
    nodemap.exec_command("UserSetLoad", &io).expect("execute");
    assert_eq!(
        nodemap.get_float("ExposureTime", &io).expect("mid-way"),
        20000.0
    );
    // The device finishes loading: the exposure changes, the command clears.
    io.device_sets(0x4008, &5000.0f64.to_be_bytes());
    io.device_sets(0x4000, &be32(0));
    assert!(nodemap.is_done("UserSetLoad", &io).expect("finished"));
    assert_eq!(
        nodemap.get_float("ExposureTime", &io).expect("after"),
        5000.0
    );
}

/// GA-36: `is_done` is a command's query.
#[test]
fn is_done_on_a_feature_that_is_not_a_command_is_a_type_error() {
    let nodemap = nodemap(SELF_CLEARING_XML);
    let err = nodemap
        .is_done("ExposureTime", &MemIo::default())
        .expect_err("not a command");
    assert!(matches!(err, GenApiError::Type { .. }), "{err:?}");
}

/// The Basler a2A4096-44g5m's `TriggerSoftware` (`Basler_a2A4096_44g5m.xml`,
/// 1479-1487) writes through `d_138` (1124-1135), an `<Integer>` whose
/// `<pIndex>` — the floating `TriggerSelector` value — selects a register per
/// trigger, and whose default is another. The `<ImposedAccessMode>WO</...>`
/// the camera puts on the command is dropped here, so completion is polled as
/// for `UserSetLoad`; entry 3's register is `RW`, the default's `WO`. The
/// unselected entry 1 holds the command value: reading it instead of the
/// selected one would never finish.
const INDEXED_COMMAND_XML: &str = r#"
    <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
        <Integer Name="TriggerSelectorValue"><Value>3</Value></Integer>
        <Command Name="TriggerSoftware">
            <pValue>TriggerSoftwareMux</pValue>
            <CommandValue>1</CommandValue>
        </Command>
        <Integer Name="TriggerSoftwareMux">
            <pIndex>TriggerSelectorValue</pIndex>
            <pValueIndexed Index="1">TriggerSoftwareReg1</pValueIndexed>
            <pValueIndexed Index="3">TriggerSoftwareReg3</pValueIndexed>
            <pValueDefault>TriggerSoftwareRegDefault</pValueDefault>
        </Integer>
        <IntReg Name="TriggerSoftwareReg1">
            <Address>0x5000</Address><Length>4</Length><AccessMode>RW</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
        <IntReg Name="TriggerSoftwareReg3">
            <Address>0x5004</Address><Length>4</Length><AccessMode>RW</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
        <IntReg Name="TriggerSoftwareRegDefault">
            <Address>0x5008</Address><Length>4</Length><AccessMode>WO</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
    </RegisterDescription>
"#;

/// GA-36 through an indexed value: §2.8.8's IsDone "always read[s] the device
/// register regardless of the state of the caches" — the register the index
/// selects now, which executing just cached at the command value.
#[test]
fn is_done_reads_the_register_an_indexed_target_selects() {
    let mut nodemap = nodemap(INDEXED_COMMAND_XML);
    let io = MemIo::with(&[(0x5000, be32(1))]);
    nodemap
        .exec_command("TriggerSoftware", &io)
        .expect("execute");
    assert_eq!(io.writes(), [(0x5004, be32(1))]);
    assert!(!nodemap.is_done("TriggerSoftware", &io).expect("running"));
    io.device_sets(0x5004, &be32(0));
    assert!(nodemap.is_done("TriggerSoftware", &io).expect("finished"));
    assert_eq!(io.reads_of(0x5004), 2, "every IsDone reads the device");
    assert_eq!(io.reads_of(0x5000), 0, "entry 1 is not selected");
}

/// GA-36 through an indexed value: "If the node is WriteOnly IsDone always
/// returns true" — when the register the index selects now is. Nothing is
/// read: the device refuses to read a write-only register.
#[test]
fn a_command_over_a_write_only_indexed_entry_is_done_at_once() {
    let mut nodemap = nodemap(INDEXED_COMMAND_XML);
    let io = MemIo::default();
    nodemap
        .set_integer("TriggerSelectorValue", 7, &io)
        .expect("select the default");
    nodemap
        .exec_command("TriggerSoftware", &io)
        .expect("execute");
    assert_eq!(io.writes(), [(0x5008, be32(1))]);
    assert!(nodemap.is_done("TriggerSoftware", &io).expect("done"));
    assert!(io.reads.borrow().is_empty(), "{:?}", io.reads.borrow());
}

/// ST-21 through an indexed value: every node a command can write through is
/// a command target — each entry its index can select and the default, not
/// only the one selected when the map was built. The index is a selector the
/// user sets, not one of them.
#[test]
fn every_entry_of_an_indexed_command_target_is_a_command_target() {
    let nodemap = nodemap(INDEXED_COMMAND_XML);
    let mut targets: Vec<&str> = nodemap
        .command_targets()
        .iter()
        .map(String::as_str)
        .collect();
    targets.sort();
    assert_eq!(
        targets,
        [
            "TriggerSoftwareMux",
            "TriggerSoftwareReg1",
            "TriggerSoftwareReg3",
            "TriggerSoftwareRegDefault",
        ]
    );
}

// ── Limits ──────────────────────────────────────────────────────────────────

/// GA-37. §2.8.5: an `<Integer>` merges the value of its `<pValue>` with its
/// own restriction parameters. A `<Min>`, `<Max>` or `<Inc>` declared on the
/// front node binds the write even though the register behind it declares
/// none — the shape of SFNC `Width` on 1 861 corpus `<Integer>` nodes.
#[test]
fn limits_on_a_pvalue_integer_bound_its_writes() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="Width">
                <pValue>WidthReg</pValue>
                <Min>16</Min><Max>4096</Max><Inc>4</Inc>
            </Integer>
            <IntReg Name="WidthReg">
                <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::default();
    for refused in [8, 17, 8192] {
        let err = nodemap
            .set_integer("Width", refused, &io)
            .expect_err("outside Min/Max/Inc");
        assert!(
            matches!(err, GenApiError::Range { .. }),
            "{refused}: {err:?}"
        );
    }
    assert!(io.writes().is_empty(), "{:?}", io.writes());
    nodemap.set_integer("Width", 20, &io).expect("16 + 1 * 4");
    assert_eq!(io.writes(), [(0x100, be32(20))]);
}

/// GA-04. A bound read from the device through `<pMin>`/`<pMax>` binds a
/// write as a declared one does, both on a register node and through
/// `<pValue>` (the fake camera's `Width` and FLIR's `Width` shapes).
#[test]
fn dynamic_bounds_bind_a_write() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="Direct">
                <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <pMin>MinReg</pMin><pMax>MaxReg</pMax>
            </Integer>
            <Integer Name="Delegating">
                <pValue>DelegatingReg</pValue>
                <pMin>MinReg</pMin><pMax>MaxReg</pMax>
            </Integer>
            <IntReg Name="DelegatingReg">
                <Address>0x104</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="MinReg">
                <Address>0x108</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="MaxReg">
                <Address>0x10C</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
        </RegisterDescription>
    "#;
    let io = MemIo::with(&[(0x108, be32(32)), (0x10C, be32(1024))]);
    for name in ["Direct", "Delegating"] {
        let mut nodemap = nodemap(XML);
        for refused in [16, 2048] {
            let err = nodemap
                .set_integer(name, refused, &io)
                .expect_err("outside [32, 1024]");
            assert!(matches!(err, GenApiError::Range { .. }), "{name}: {err:?}");
        }
        nodemap.set_integer(name, 512, &io).expect(name);
    }
    assert_eq!(io.writes(), [(0x100, be32(512)), (0x104, be32(512))]);
}

/// GA-33. `<pInc>` on an `<Integer>` binds the write and is the increment the
/// feature reports (377 corpus nodes, 27 documents).
#[test]
fn an_integer_p_inc_binds_the_write_and_the_reported_range() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="OffsetX">
                <pValue>OffsetXReg</pValue>
                <Min>16</Min><Max>1024</Max>
                <pInc>OffsetXInc</pInc>
            </Integer>
            <IntReg Name="OffsetXReg">
                <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="OffsetXInc">
                <Address>0x104</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::with(&[(0x100, be32(32)), (0x104, be32(8))]);
    let state = nodemap.feature_state("OffsetX", &io).expect("state");
    assert_eq!(
        state.range,
        Some(ValueRange {
            min: 16.0,
            max: 1024.0,
            inc: Some(8.0)
        })
    );
    let err = nodemap
        .set_integer("OffsetX", 20, &io)
        .expect_err("16 + 4 is not a step of 8");
    assert!(matches!(err, GenApiError::Range { .. }), "{err:?}");
    nodemap.set_integer("OffsetX", 24, &io).expect("16 + 8");
    assert_eq!(io.writes(), [(0x100, be32(24))]);
}

/// A Basler acA4024-8gm's `ExposureTimeAbs`, with the limits its registers
/// hold: the time goes through a `<Converter>` into an `<Integer>` that takes
/// 35 us and every 35 us more. pylon sets 1015 us on the camera when asked for
/// 1000, and GenICam's reference implementation writes the same values as here.
#[test]
fn a_float_over_a_stepped_integer_goes_to_the_nearest_step() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Float Name="ExposureTimeAbs"><pValue>N578</pValue><Unit>us</Unit></Float>
            <Converter Name="N578">
                <FormulaTo>FROM</FormulaTo><FormulaFrom>TO</FormulaFrom>
                <pValue>ExposureTimeRaw</pValue><Slope>Increasing</Slope>
            </Converter>
            <Integer Name="ExposureTimeRaw">
                <pValue>N574</pValue>
                <pMin>N575</pMin><pMax>N576</pMax><pInc>N577</pInc>
            </Integer>
            <IntReg Name="N574">
                <Address>0x40464</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="N575">
                <Address>0x40468</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="N576">
                <Address>0x4046C</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="N577">
                <Address>0x40470</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::with(&[
        (0x40464, be32(10_010)),
        (0x40468, be32(35)),
        (0x4046C, be32(10_000_000)),
        (0x40470, be32(35)),
    ]);
    let asked = [35.0, 36.0, 500.0, 1000.0, 1015.0, 1032.4, 1032.5, 33_300.0];
    let steps = [35, 35, 490, 1015, 1015, 1015, 1050, 33_285];
    for us in asked {
        nodemap.set_float("ExposureTimeAbs", us, &io).expect("us");
    }
    assert_eq!(io.writes(), steps.map(|raw| (0x40464, be32(raw))));

    // Too short, too long, and rounded up past the longest step.
    for us in [10.0, 10_000_100.0] {
        let err = nodemap.set_float("ExposureTimeAbs", us, &io);
        assert!(
            matches!(err, Err(GenApiError::Range { .. })),
            "{us}: {err:?}"
        );
    }
    io.device_sets(0x4046C, &be32(1000));
    nodemap.invalidate_all();
    let err = nodemap.set_float("ExposureTimeAbs", 1000.0, &io);
    assert!(matches!(err, Err(GenApiError::Range { .. })), "{err:?}");
    // Who writes the integer itself sees its steps, and has to hit one.
    let err = nodemap.set_integer("ExposureTimeRaw", 500, &io);
    assert!(matches!(err, Err(GenApiError::Range { .. })), "{err:?}");
    assert_eq!(io.writes().len(), steps.len());
}

/// Steps are counted in integers: a value beyond a float's 53 bits that is on
/// one stays there, and so does one far from a minimum at the end of the range.
/// A half goes up below zero too.
#[test]
fn the_nearest_step_is_right_for_any_integer() {
    for (min, max, inc, value, step) in [
        (
            0,
            1 << 54,
            2,
            9_007_199_254_740_994.0,
            9_007_199_254_740_994,
        ),
        (i64::MIN, i64::MAX, 2, 0.0, 0),
        (i64::MIN, i64::MAX, 2, 1.0, 2),
        (-100, 100, 10, -35.0, -30),
        (-100, 100, 10, -35.1, -40),
        (-100, 100, 10, -34.9, -30),
        (0, 100, 5, 7.4, 5),
        (0, 100, 5, 7.5, 10),
    ] {
        let xml = format!(
            r#"
            <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
                <Converter Name="Value">
                    <FormulaTo>FROM</FormulaTo><FormulaFrom>TO</FormulaFrom>
                    <pValue>Steps</pValue>
                </Converter>
                <Integer Name="Steps">
                    <pValue>Reg</pValue><Min>{min}</Min><Max>{max}</Max><Inc>{inc}</Inc>
                </Integer>
                <IntReg Name="Reg">
                    <Address>0x100</Address><Length>8</Length><AccessMode>RW</AccessMode>
                    <Sign>Signed</Sign><Endianess>BigEndian</Endianess>
                </IntReg>
            </RegisterDescription>
            "#
        );
        let io = MemIo::default();
        let set = nodemap(&xml).set_float("Value", value, &io);
        assert!(set.is_ok(), "{value} in {min}..={max} by {inc}: {set:?}");
        let written: i64 = step;
        assert_eq!(io.writes(), [(0x100, written.to_be_bytes().to_vec())]);
    }
}

/// GA-33. §2.8.9: a `<Float>` has `<pMin>`/`<pMax>` too (390/372 corpus
/// nodes). FLIR's `ExposureTime` takes both from `<IntSwissKnife>`s over
/// device registers; here they are plain registers.
#[test]
fn float_dynamic_bounds_bind_the_write_and_the_reported_range() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Float Name="ExposureTime">
                <pValue>ExposureTimeReg</pValue>
                <pMin>ExposureTimeMin</pMin>
                <pMax>ExposureTimeMax</pMax>
            </Float>
            <FloatReg Name="ExposureTimeReg">
                <Address>0x100</Address><Length>8</Length><AccessMode>RW</AccessMode>
                <Endianess>BigEndian</Endianess>
            </FloatReg>
            <FloatReg Name="ExposureTimeMin">
                <Address>0x108</Address><Length>8</Length><AccessMode>RO</AccessMode>
                <Endianess>BigEndian</Endianess>
            </FloatReg>
            <FloatReg Name="ExposureTimeMax">
                <Address>0x110</Address><Length>8</Length><AccessMode>RO</AccessMode>
                <Endianess>BigEndian</Endianess>
            </FloatReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::with(&[
        (0x100, 5000.0f64.to_be_bytes().to_vec()),
        (0x108, 12.5f64.to_be_bytes().to_vec()),
        (0x110, 30000.0f64.to_be_bytes().to_vec()),
    ]);
    let state = nodemap.feature_state("ExposureTime", &io).expect("state");
    assert_eq!(state.value, FeatureValue::Float(5000.0));
    assert_eq!(
        state.range,
        Some(ValueRange {
            min: 12.5,
            max: 30000.0,
            inc: None
        })
    );
    for refused in [10.0, 30000.5] {
        let err = nodemap
            .set_float("ExposureTime", refused, &io)
            .expect_err("outside [12.5, 30000]");
        assert!(
            matches!(err, GenApiError::Range { .. }),
            "{refused}: {err:?}"
        );
    }
    assert!(io.writes().is_empty(), "{:?}", io.writes());
    nodemap
        .set_float("ExposureTime", 20000.0, &io)
        .expect("inside");
    assert_eq!(io.writes(), [(0x100, 20000.0f64.to_be_bytes().to_vec())]);
}

/// GA-07. §2.8.13: a `<Converter>` reports its `<pValue>`'s range through
/// `<FormulaFrom>`, and `<Slope>Decreasing</Slope>` means the raw maximum
/// becomes the feature's minimum. `Increasing` keeps the order and
/// `Automatic` (the §3.2 default) finds it by probing.
#[test]
fn a_converter_reports_its_range_through_its_slope() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="Raw">
                <pValue>RawReg</pValue>
                <Min>10</Min><Max>50</Max>
            </Integer>
            <IntReg Name="RawReg">
                <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <Converter Name="Down">
                <FormulaTo>100 - FROM</FormulaTo>
                <FormulaFrom>100 - TO</FormulaFrom>
                <pValue>Raw</pValue>
                <Slope>Decreasing</Slope>
            </Converter>
            <Converter Name="Up">
                <FormulaTo>FROM / 2</FormulaTo>
                <FormulaFrom>TO * 2</FormulaFrom>
                <pValue>Raw</pValue>
                <Slope>Increasing</Slope>
            </Converter>
            <Converter Name="Probed">
                <FormulaTo>200 - FROM</FormulaTo>
                <FormulaFrom>200 - TO</FormulaFrom>
                <pValue>Raw</pValue>
            </Converter>
            <SwissKnife Name="DownSpan">
                <pVariable Name="D">Down</pVariable>
                <Formula>D.Max - D.Min</Formula>
            </SwissKnife>
        </RegisterDescription>
    "#;
    let nodemap = nodemap(XML);
    let io = MemIo::with(&[(0x100, be32(20))]);
    let range = |name: &str| nodemap.feature_state(name, &io).expect(name).range;
    let span = |min: f64, max: f64| {
        Some(ValueRange {
            min,
            max,
            inc: None,
        })
    };
    // 100 - 50 = 50 is the smallest feature value, 100 - 10 = 90 the largest.
    assert_eq!(range("Down"), span(50.0, 90.0));
    assert_eq!(range("Up"), span(20.0, 100.0));
    assert_eq!(range("Probed"), span(150.0, 190.0));
    assert_eq!(nodemap.get_float("DownSpan", &io).expect("span"), 40.0);
}

/// GA-34. A bound declared as exactly `i64::MIN`/`i64::MAX` is a declared
/// bound, not a missing one, so the feature reports a range.
#[test]
fn a_declared_full_domain_bound_is_reported() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="Counter">
                <Address>0x100</Address><Length>8</Length><AccessMode>RW</AccessMode>
                <Min>-9223372036854775808</Min>
                <Max>9223372036854775807</Max>
                <Sign>Signed</Sign>
            </Integer>
        </RegisterDescription>
    "#;
    let nodemap = nodemap(XML);
    let state = nodemap
        .feature_state("Counter", &MemIo::default())
        .expect("state");
    assert_eq!(
        state.range,
        Some(ValueRange {
            min: i64::MIN as f64,
            max: i64::MAX as f64,
            inc: None
        })
    );
}

// ── Floating values ─────────────────────────────────────────────────────────

/// GenICam Standard v2.1.1 §2.8.5's own example: an `<Integer>` with a
/// `<Value>` and no `<pValue>` "is a 'floating' variable that can be set by
/// the user to any value allowed by the restriction parameters. The given
/// constant is the start value." 319 features in 32 corpus documents write
/// through one — AVT's `TriggerSelector` (`AVT_Manta_G125B.xml:867`), Sony's
/// `UserSetSelector` (`Sony_CVC_EH6300.xml:4778`) — and every such write
/// failed with "no addressing or pValue".
#[test]
fn a_floating_integer_holds_what_is_written_within_its_limits() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="Index">
                <Value>0</Value>
                <Min>0</Min>
                <Max>255</Max>
                <Inc>2</Inc>
            </Integer>
            <IntSwissKnife Name="Doubled">
                <pVariable Name="I">Index</pVariable>
                <Formula>I * 2</Formula>
            </IntSwissKnife>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::default();
    assert_eq!(nodemap.get_integer("Index", &io).expect("start"), 0);
    assert_eq!(nodemap.get_integer("Doubled", &io).expect("start"), 0);
    nodemap
        .set_integer("Index", 4, &io)
        .expect("0, 2, 4, ..., 254");
    assert_eq!(nodemap.get_integer("Index", &io).expect("written"), 4);
    assert_eq!(nodemap.get_integer("Doubled", &io).expect("follows"), 8);
    for refused in [3, 256] {
        let err = nodemap
            .set_integer("Index", refused, &io)
            .expect_err("outside the restriction parameters");
        assert!(
            matches!(err, GenApiError::Range { .. }),
            "{refused}: {err:?}"
        );
    }
    assert_eq!(nodemap.get_integer("Index", &io).expect("unchanged"), 4);
    // A floating value lives in the nodemap, not in the device: invalidation
    // must not reset it to the start value.
    nodemap.invalidate("Index");
    assert_eq!(nodemap.get_integer("Index", &io).expect("kept"), 4);
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

/// Backlog GA-49. §2.8.9 gives a `<Float>` the `<Value>` of §2.8.5: with no
/// `<pValue>`, a floating variable whose start value it is. 23 `<Float>`s in
/// 4 corpus documents carry their value this way, TIS's `GainDbPerRawStep`
/// (`TIS_dmk_33GX174.xml`) among them, and every one had no value source.
#[test]
fn a_floating_float_holds_what_is_written_within_its_limits() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Float Name="GainDbPerRawStep">
                <Value>1e-1</Value>
                <Min>0</Min>
                <Max>1</Max>
            </Float>
            <SwissKnife Name="Doubled">
                <pVariable Name="S">GainDbPerRawStep</pVariable>
                <Formula>S * 2</Formula>
            </SwissKnife>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::default();
    assert_eq!(
        nodemap.get_float("GainDbPerRawStep", &io).expect("start"),
        0.1
    );
    assert_eq!(nodemap.get_float("Doubled", &io).expect("start"), 0.2);
    nodemap
        .set_float("GainDbPerRawStep", 0.25, &io)
        .expect("within [0, 1]");
    assert_eq!(
        nodemap.get_float("GainDbPerRawStep", &io).expect("written"),
        0.25
    );
    assert_eq!(nodemap.get_float("Doubled", &io).expect("follows"), 0.5);
    let err = nodemap
        .set_float("GainDbPerRawStep", 2.0, &io)
        .expect_err("above the maximum");
    assert!(matches!(err, GenApiError::Range { .. }), "{err:?}");
    nodemap.invalidate("GainDbPerRawStep");
    assert_eq!(
        nodemap.get_float("GainDbPerRawStep", &io).expect("kept"),
        0.25
    );
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

// ── Indexed values ──────────────────────────────────────────────────────────

/// `aravis_genicam.xml`'s `Table`, `FloatTable`, `Multiplexer` and
/// `FloatMultiplexer`: an `<Integer>` or `<Float>` whose `<pIndex>` selects a
/// `<ValueIndexed>` constant or a `<pValueIndexed>` node, and an index no
/// entry names its `<ValueDefault>` or `<pValueDefault>` (GenICam Standard
/// v2.1.1 §2.8.5, §2.8.9). Every entry node here is floating, so nothing
/// reaches a device.
const INDEXED_XML: &str = r#"
    <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
        <Integer Name="Table">
            <pIndex>TableSelector</pIndex>
            <ValueIndexed Index="10">100</ValueIndexed>
            <ValueIndexed Index="20">200</ValueIndexed>
            <ValueDefault>600</ValueDefault>
        </Integer>
        <Integer Name="TableSelector"><Value>20</Value></Integer>
        <Float Name="FloatTable">
            <pIndex>TableSelector</pIndex>
            <ValueIndexed Index="10">100.1</ValueIndexed>
            <ValueIndexed Index="20">200.2</ValueIndexed>
            <ValueDefault>600.6</ValueDefault>
        </Float>
        <Integer Name="Multiplexer">
            <pIndex>TableSelector</pIndex>
            <pValueIndexed Index="10">MultiplexerEntry0</pValueIndexed>
            <pValueIndexed Index="20">MultiplexerEntry1</pValueIndexed>
            <pValueDefault>MultiplexerDefaultValue</pValueDefault>
        </Integer>
        <Integer Name="MultiplexerEntry0"><Value>100</Value></Integer>
        <Integer Name="MultiplexerEntry1"><Value>200</Value></Integer>
        <Integer Name="MultiplexerDefaultValue"><Value>600</Value></Integer>
        <Float Name="FloatMultiplexer">
            <pIndex>TableSelector</pIndex>
            <pValueIndexed Index="10">FloatMultiplexerEntry0</pValueIndexed>
            <pValueIndexed Index="20">FloatMultiplexerEntry1</pValueIndexed>
            <pValueDefault>FloatMultiplexerDefaultValue</pValueDefault>
        </Float>
        <Float Name="FloatMultiplexerEntry0"><Value>100.1</Value></Float>
        <Float Name="FloatMultiplexerEntry1"><Value>200.2</Value></Float>
        <Float Name="FloatMultiplexerDefaultValue"><Value>600.6</Value></Float>
    </RegisterDescription>
"#;

/// A constant entry or default is floating, as a `<Value>` is: a write is
/// kept for that entry alone, and the others keep theirs.
#[test]
fn an_indexed_table_holds_a_value_per_index() {
    let mut nodemap = nodemap(INDEXED_XML);
    let io = MemIo::default();
    assert_eq!(nodemap.get_integer("Table", &io).expect("20"), 200);
    assert_eq!(nodemap.get_float("FloatTable", &io).expect("20"), 200.2);
    nodemap.set_integer("Table", 150, &io).expect("write 20");
    nodemap
        .set_float("FloatTable", 150.15, &io)
        .expect("write 20");
    for (index, integer, float) in [(-1, 600, 600.6), (10, 100, 100.1), (20, 150, 150.15)] {
        nodemap
            .set_integer("TableSelector", index, &io)
            .expect("select");
        assert_eq!(nodemap.get_integer("Table", &io).expect("read"), integer);
        assert_eq!(nodemap.get_float("FloatTable", &io).expect("read"), float);
    }
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

/// A `<pValueIndexed>` entry is read and written through the node it names.
#[test]
fn an_indexed_multiplexer_reads_and_writes_the_node_its_index_selects() {
    let mut nodemap = nodemap(INDEXED_XML);
    let io = MemIo::default();
    assert_eq!(nodemap.get_integer("Multiplexer", &io).expect("20"), 200);
    assert_eq!(
        nodemap.get_float("FloatMultiplexer", &io).expect("20"),
        200.2
    );
    nodemap.set_integer("Multiplexer", 150, &io).expect("write");
    nodemap
        .set_float("FloatMultiplexer", 150.15, &io)
        .expect("write");
    assert_eq!(nodemap.get_integer("MultiplexerEntry1", &io).unwrap(), 150);
    assert_eq!(nodemap.get_integer("MultiplexerEntry0", &io).unwrap(), 100);
    assert_eq!(
        nodemap.get_float("FloatMultiplexerEntry1", &io).unwrap(),
        150.15
    );
    assert_eq!(
        nodemap.get_float("FloatMultiplexerEntry0", &io).unwrap(),
        100.1
    );
    nodemap
        .set_integer("TableSelector", -1, &io)
        .expect("select");
    assert_eq!(nodemap.get_integer("Multiplexer", &io).unwrap(), 600);
    assert_eq!(nodemap.get_float("FloatMultiplexer", &io).unwrap(), 600.6);
    // The index node and every entry are dependencies.
    for provider in [
        "TableSelector",
        "MultiplexerEntry0",
        "MultiplexerDefaultValue",
    ] {
        assert!(
            nodemap
                .dependents(provider)
                .iter()
                .any(|d| d == "Multiplexer"),
            "{provider}: {:?}",
            nodemap.dependents(provider)
        );
    }
}

/// An indexed value's bounds and access are those of the node its index
/// selects, as a `<pValue>`'s are: the registers here differ in both.
#[test]
fn an_indexed_value_takes_bounds_and_access_from_the_node_it_selects() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="Selector"><Value>0</Value></Integer>
            <Integer Name="Mode">
                <pIndex>Selector</pIndex>
                <pValueIndexed Index="0">ModeA</pValueIndexed>
                <pValueIndexed Index="1">ModeB</pValueIndexed>
            </Integer>
            <Integer Name="ModeA"><pValue>ModeAReg</pValue><Min>0</Min><Max>10</Max></Integer>
            <IntReg Name="ModeAReg">
                <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="ModeB">
                <Address>0x104</Address><Length>4</Length><AccessMode>RO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::with(&[(0x100, be32(3)), (0x104, be32(4))]);
    assert_eq!(
        nodemap.effective_access_mode("Mode", &io).unwrap(),
        viva_genapi::AccessMode::RW
    );
    assert_eq!(
        nodemap.feature_state("Mode", &io).unwrap().range,
        Some(ValueRange {
            min: 0.0,
            max: 10.0,
            inc: None
        })
    );
    let err = nodemap
        .set_integer("Mode", 11, &io)
        .expect_err("ModeA's maximum is 10");
    assert!(matches!(err, GenApiError::Range { .. }), "{err:?}");
    nodemap.set_integer("Mode", 10, &io).expect("within ModeA");
    assert_eq!(io.writes(), [(0x100, be32(10))]);

    nodemap.set_integer("Selector", 1, &io).expect("select B");
    assert_eq!(nodemap.get_integer("Mode", &io).unwrap(), 4);
    assert_eq!(
        nodemap.effective_access_mode("Mode", &io).unwrap(),
        viva_genapi::AccessMode::RO
    );
    let err = nodemap
        .set_integer("Mode", 5, &io)
        .expect_err("ModeB is read-only");
    assert!(matches!(err, GenApiError::Access { .. }), "{err:?}");
    assert_eq!(io.writes_to(0x104), Vec::<Vec<u8>>::new());
}

/// An indexed value whose selected node is write-only, by its own access mode
/// or by one it imposes, has no value to read, as a plain write-only feature
/// has none: its state says so and nothing is read. The Basler
/// a2A4096-44g5m's command multiplexers select `WO` registers this way
/// (`Basler_a2A4096_44g5m.xml`, `d_138`'s `d_1261`).
#[test]
fn the_state_of_an_indexed_value_selecting_a_write_only_node_has_no_value() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="Selector"><Value>1</Value></Integer>
            <Integer Name="Key">
                <pIndex>Selector</pIndex>
                <pValueIndexed Index="0">KeyReg0</pValueIndexed>
                <pValueIndexed Index="1">KeyReg1</pValueIndexed>
                <pValueDefault>KeyImposed</pValueDefault>
            </Integer>
            <IntReg Name="KeyReg0">
                <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <IntReg Name="KeyReg1">
                <Address>0x104</Address><Length>4</Length><AccessMode>WO</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <Integer Name="KeyImposed">
                <ImposedAccessMode>WO</ImposedAccessMode>
                <pValue>KeyReg2</pValue>
            </Integer>
            <IntReg Name="KeyReg2">
                <Address>0x108</Address><Length>4</Length><AccessMode>RW</AccessMode>
                <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
            </IntReg>
            <Float Name="Level">
                <pIndex>Selector</pIndex>
                <pValueIndexed Index="0">LevelReg0</pValueIndexed>
                <pValueIndexed Index="1">LevelReg1</pValueIndexed>
                <pValueDefault>LevelImposed</pValueDefault>
            </Float>
            <FloatReg Name="LevelReg0">
                <Address>0x200</Address><Length>8</Length><AccessMode>RW</AccessMode>
                <Endianess>BigEndian</Endianess>
            </FloatReg>
            <FloatReg Name="LevelReg1">
                <Address>0x208</Address><Length>8</Length><AccessMode>WO</AccessMode>
                <Endianess>BigEndian</Endianess>
            </FloatReg>
            <Float Name="LevelImposed">
                <ImposedAccessMode>WO</ImposedAccessMode>
                <pValue>LevelReg2</pValue>
            </Float>
            <FloatReg Name="LevelReg2">
                <Address>0x210</Address><Length>8</Length><AccessMode>RW</AccessMode>
                <Endianess>BigEndian</Endianess>
            </FloatReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::with(&[
        (0x100, be32(5)),
        (0x104, be32(6)),
        (0x108, be32(7)),
        (0x200, 2.5f64.to_be_bytes().to_vec()),
        (0x208, 3.5f64.to_be_bytes().to_vec()),
        (0x210, 4.5f64.to_be_bytes().to_vec()),
    ]);
    for index in [1, 7] {
        nodemap.set_integer("Selector", index, &io).expect("select");
        for name in ["Key", "Level"] {
            let state = nodemap
                .feature_state(name, &io)
                .unwrap_or_else(|e| panic!("{name} at {index}: {e}"));
            assert_eq!(state.value, FeatureValue::None, "{name} at {index}");
            assert_eq!(
                state.access,
                Some(viva_genapi::AccessMode::WO),
                "{name} at {index}"
            );
        }
    }
    assert!(io.reads.borrow().is_empty(), "{:?}", io.reads.borrow());

    nodemap.set_integer("Selector", 0, &io).expect("select 0");
    let state = |name: &str| nodemap.feature_state(name, &io).expect(name).value;
    assert_eq!(state("Key"), FeatureValue::Integer(5));
    assert_eq!(state("Level"), FeatureValue::Float(2.5));
}

/// An index no entry names, on a node with no default, has no value: a typed
/// error naming the index, and no register is read or written for it.
#[test]
fn an_index_without_an_entry_or_a_default_is_refused() {
    const XML: &str = r#"
        <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
            <Integer Name="Selector"><Value>7</Value></Integer>
            <Integer Name="Mode">
                <pIndex>Selector</pIndex>
                <pValueIndexed Index="3">ModeReg</pValueIndexed>
            </Integer>
            <IntReg Name="ModeReg">
                <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode>
            </IntReg>
        </RegisterDescription>
    "#;
    let mut nodemap = nodemap(XML);
    let io = MemIo::default();
    let refused = |err: &GenApiError| {
        matches!(
            err,
            GenApiError::NoIndexedValue { name, index_node, index: 7 }
                if name == "Mode" && index_node == "Selector"
        )
    };
    let err = nodemap
        .get_integer("Mode", &io)
        .expect_err("no entry for 7");
    assert!(refused(&err), "{err:?}");
    let err = nodemap
        .set_integer("Mode", 1, &io)
        .expect_err("no entry for 7");
    assert!(refused(&err), "{err:?}");
    assert!(io.reads.borrow().is_empty(), "{:?}", io.reads.borrow());
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

// ── Selectors ───────────────────────────────────────────────────────────────

/// The Basler acA1600-20gm gain block (`Basler_acA1600_20gm.xml:518-547`, the
/// `GainSelector` that names `GainRaw` in `<pSelected>`), cut down: the
/// selected feature's register is not addressed through the selector, so
/// `<pSelected>` is the only link between the two.
const SELECTOR_XML: &str = r#"
    <RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
        <Enumeration Name="GainSelector">
            <pSelected>GainRaw</pSelected>
            <EnumEntry Name="All"><Value>0</Value></EnumEntry>
            <EnumEntry Name="Red"><Value>1</Value></EnumEntry>
            <pValue>GainSelectorReg</pValue>
        </Enumeration>
        <IntReg Name="GainSelectorReg">
            <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
        <Integer Name="GainRaw">
            <pValue>GainRawReg</pValue>
        </Integer>
        <IntReg Name="GainRawReg">
            <Address>0x104</Address><Length>4</Length><AccessMode>RW</AccessMode>
            <Sign>Unsigned</Sign><Endianess>BigEndian</Endianess>
        </IntReg>
    </RegisterDescription>
"#;

/// GA-03. §2.8.4: `<pSelected>` sits on the selector and names the features
/// it selects, which "will show a different value depending on the value of
/// selector node". So writing the selector must make the selected feature
/// read the device again.
#[test]
fn writing_a_selector_refreshes_the_features_it_selects() {
    let mut nodemap = nodemap(SELECTOR_XML);
    let io = MemIo::with(&[(0x104, be32(7))]);
    assert_eq!(nodemap.get_integer("GainRaw", &io).expect("All"), 7);

    // The device now shows the red channel's gain behind the same register.
    io.device_sets(0x104, &be32(9));
    assert_eq!(
        nodemap.get_integer("GainRaw", &io).expect("cached"),
        7,
        "negative control: nothing has invalidated GainRaw yet"
    );
    nodemap
        .set_enum("GainSelector", "Red", &io)
        .expect("select Red");
    assert_eq!(nodemap.get_integer("GainRaw", &io).expect("Red"), 9);
}

/// GA-03: the edge runs selector → selected and not the other way round.
#[test]
fn p_selected_edges_run_from_the_selector_to_the_selected() {
    let nodemap = nodemap(SELECTOR_XML);
    assert!(
        nodemap
            .invalidated_by("GainSelector")
            .contains(&"GainRaw".to_string()),
        "{:?}",
        nodemap.invalidated_by("GainSelector")
    );
    assert!(
        !nodemap
            .invalidated_by("GainRaw")
            .contains(&"GainSelector".to_string()),
        "{:?}",
        nodemap.invalidated_by("GainRaw")
    );
}

/// GenICam Standard v2.1.1 §2.8.3: "a register can have multiple entries for
/// the `<Address>`, `<pAddress>`, and/or `<IntSwissKnife>` types. The values
/// of these entries are summed". The §2.8.4 LUT example addresses its entry
/// through an embedded knife alone; Baumer's GigE cameras address 134
/// registers the same way, a `<MaskedIntReg>` per selected interface
/// (`Baumer_HXG20.xml`'s `funcRegGevMACAddressHigh`). Backlog GA-17: the
/// knife was dropped, so the register had no address at all.
const EMBEDDED_KNIFE_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="LUTIndex">
    <Value>0</Value>
    <Min>0</Min>
    <Max>255</Max>
    <pSelected>LUTEntry</pSelected>
  </Integer>
  <IntReg Name="LUTEntry">
    <IntSwissKnife Name="LUTEntryAddress">
      <pVariable Name="INDEX">LUTIndex</pVariable>
      <Formula>0xff00 + INDEX * 4</Formula>
    </IntSwissKnife>
    <Length>4</Length>
    <AccessMode>RW</AccessMode>
    <pPort>Device</pPort>
    <Sign>Unsigned</Sign>
    <Endianess>LittleEndian</Endianess>
  </IntReg>
  <Integer Name="GevInterfaceSelector">
    <Value>0</Value>
    <Min>0</Min>
    <Max>3</Max>
  </Integer>
  <MaskedIntReg Name="GevMACAddressHigh">
    <Address>0x10</Address>
    <IntSwissKnife Name="funcRegGevMACAddressHigh">
      <pVariable Name="INTERFACE">GevInterfaceSelector</pVariable>
      <Formula>(INTERFACE = 0)? 0x0008 : 0x0680 + (INTERFACE-1)*0x80</Formula>
    </IntSwissKnife>
    <Length>4</Length>
    <AccessMode>RO</AccessMode>
    <pPort>Device</pPort>
    <LSB>31</LSB>
    <MSB>16</MSB>
    <Sign>Unsigned</Sign>
    <Endianess>BigEndian</Endianess>
  </MaskedIntReg>
  <Port Name="Device"/>
</RegisterDescription>
"#;

/// The embedded knife is an address term: the register reads at the sum of
/// its terms, and follows the knife's variables when they change.
#[test]
fn an_embedded_intswissknife_is_an_address_term() {
    let mut nodemap = nodemap(EMBEDDED_KNIFE_XML);
    let io = MemIo::with(&[
        (0xff00, 11u32.to_le_bytes().to_vec()),
        (0xff0c, 33u32.to_le_bytes().to_vec()),
        // 0x10 + 0x0008, then 0x10 + 0x0680 + 0x80 for interface 2. In a
        // big-endian register's bit numbering bit 31 is the least
        // significant, so LSB 31 / MSB 16 is the low half: GigE Vision's
        // bootstrap 0x0008 keeps the MAC's top two bytes there.
        (0x18, be32(0x0000_1234)),
        (0x710, be32(0x0000_ABCD)),
    ]);
    assert_eq!(nodemap.get_integer("LUTEntry", &io).expect("entry 0"), 11);
    nodemap.set_integer("LUTIndex", 3, &io).expect("index 3");
    assert_eq!(nodemap.get_integer("LUTEntry", &io).expect("entry 3"), 33);

    assert_eq!(
        nodemap
            .get_integer("GevMACAddressHigh", &io)
            .expect("interface 0"),
        0x1234
    );
    nodemap
        .set_integer("GevInterfaceSelector", 2, &io)
        .expect("interface 2");
    assert_eq!(
        nodemap
            .get_integer("GevMACAddressHigh", &io)
            .expect("interface 2"),
        0xABCD
    );
    assert!(nodemap.skipped().is_empty(), "{:?}", nodemap.skipped());
}

// ── A string longer than its register ───────────────────────────────────────

/// A `<StringReg>` of 16 bytes, and a `<String>` over it.
const STRING_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <String Name="Label"><pValue>LabelReg</pValue></String>
  <StringReg Name="LabelReg"><Address>0x100</Address><Length>16</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></StringReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

/// A value longer than the register is refused whole, instead of the device
/// keeping its first 16 bytes; one that fills the register exactly is kept.
#[test]
fn a_string_longer_than_its_register_is_refused() {
    let mut nodemap = nodemap(STRING_XML);
    let io = MemIo::default();
    let err = nodemap
        .set_string("Label", "0123456789ABCDEFG", &io)
        .expect_err("17 bytes into 16");
    assert!(matches!(err, GenApiError::InvalidText { .. }), "{err}");
    assert!(io.writes().is_empty(), "{:?}", io.writes());

    nodemap
        .set_string("Label", "0123456789ABCDEF", &io)
        .expect("16 bytes into 16");
    assert_eq!(io.writes_to(0x100), vec![b"0123456789ABCDEF".to_vec()]);
    // Bytes, not characters: 9 two-byte characters need 18.
    assert!(nodemap.set_string("Label", "ééééééééé", &io).is_err());
}

// ── A float's increment ─────────────────────────────────────────────────────

/// An `ExposureTime` shape: a `<Float>` whose bounds
/// and increment are registers. GenICam Standard
/// v2.1.1 §2.8.9 gives a `<Float>` an `<Inc>` or `<pInc>` that is reported and
/// not verified on writing.
const FLOAT_INC_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Float Name="Exposure"><pValue>ExposureReg</pValue><pMin>MinReg</pMin><pMax>MaxReg</pMax><pInc>IncReg</pInc></Float>
  <Float Name="Fixed"><Value>1</Value><Min>0</Min><Max>10</Max><Inc>0.25</Inc></Float>
  <FloatReg Name="ExposureReg"><Address>0x100</Address><Length>8</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></FloatReg>
  <FloatReg Name="MinReg"><Address>0x108</Address><Length>8</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></FloatReg>
  <FloatReg Name="MaxReg"><Address>0x110</Address><Length>8</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></FloatReg>
  <FloatReg Name="IncReg"><Address>0x118</Address><Length>8</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></FloatReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

#[test]
fn a_float_reports_its_increment() {
    let mut nodemap = nodemap(FLOAT_INC_XML);
    let io = MemIo::with(&[
        (0x108, 50.0f64.to_le_bytes().to_vec()),
        (0x110, 1000.0f64.to_le_bytes().to_vec()),
        (0x118, 12.5f64.to_le_bytes().to_vec()),
    ]);
    let range = |nodemap: &NodeMap, name: &str| {
        nodemap
            .feature_state(name, &io)
            .expect("state")
            .range
            .expect("range")
    };
    assert_eq!(range(&nodemap, "Exposure").inc, Some(12.5));
    assert_eq!(range(&nodemap, "Fixed").inc, Some(0.25));
    let declared = nodemap.node("Fixed").expect("node").inc();
    assert!(matches!(declared, Some(viva_genapi::Value::Float(inc)) if inc == 0.25));

    // Not verified on writing: an off-increment write is accepted.
    nodemap.set_float("Exposure", 61.0, &io).expect("write");
    assert_eq!(io.writes_to(0x100), vec![61.0f64.to_le_bytes().to_vec()]);
}

// ── <StructEntry> predicates ────────────────────────────────────────────────

/// An inquiry register whose bits say whether a second register's field is
/// implemented and available, as the version entries of some cameras do (GenICam Standard v2.1.1 §2.8.6: an
/// entry is a node of its own, with the predicates it declares). `Guarded`
/// declares them on the entry; `Shared` on its `<StructReg>`.
const STRUCT_ENTRY_PREDICATES_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <StructReg Comment="Inq">
    <Address>0x800</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort>
    <Cachable>NoCache</Cachable><Endianess>LittleEndian</Endianess>
    <StructEntry Name="Impl"><Bit>0</Bit></StructEntry>
    <StructEntry Name="Avail"><Bit>1</Bit></StructEntry>
    <StructEntry Name="Lock"><Bit>2</Bit></StructEntry>
  </StructReg>
  <StructReg Comment="Guarded">
    <Address>0x810</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort>
    <Cachable>NoCache</Cachable><Endianess>LittleEndian</Endianess>
    <StructEntry Name="Guarded">
      <pIsImplemented>Impl</pIsImplemented><pIsAvailable>Avail</pIsAvailable><pIsLocked>Lock</pIsLocked>
      <LSB>0</LSB><MSB>7</MSB>
    </StructEntry>
  </StructReg>
  <StructReg Comment="Shared">
    <Address>0x820</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort>
    <Cachable>NoCache</Cachable><Endianess>LittleEndian</Endianess>
    <pIsAvailable>Avail</pIsAvailable>
    <StructEntry Name="Shared"><LSB>0</LSB><MSB>7</MSB></StructEntry>
  </StructReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

#[test]
fn a_struct_entrys_own_predicates_gate_its_availability_and_writes() {
    let mut nodemap = nodemap(STRUCT_ENTRY_PREDICATES_XML);
    let io = MemIo::default();

    // 0b000: not implemented.
    io.device_sets(0x800, &0u32.to_le_bytes());
    assert!(!nodemap.is_implemented("Guarded", &io).unwrap());
    assert!(!nodemap.is_available("Guarded", &io).unwrap());

    // 0b001: implemented, not available.
    io.device_sets(0x800, &1u32.to_le_bytes());
    assert!(nodemap.is_implemented("Guarded", &io).unwrap());
    assert!(!nodemap.is_available("Guarded", &io).unwrap());
    assert!(matches!(
        nodemap.set_integer("Guarded", 9, &io),
        Err(GenApiError::Unavailable(_))
    ));
    assert!(io.writes().is_empty(), "{:?}", io.writes());

    // 0b011: available, writable.
    io.device_sets(0x800, &3u32.to_le_bytes());
    assert!(nodemap.is_available("Guarded", &io).unwrap());
    nodemap.set_integer("Guarded", 9, &io).expect("write");
    assert_eq!(io.writes_to(0x810).len(), 1);

    // 0b111: locked by `Lock`.
    io.device_sets(0x800, &7u32.to_le_bytes());
    assert!(matches!(
        nodemap.set_integer("Guarded", 10, &io),
        Err(GenApiError::Locked { .. })
    ));
}

#[test]
fn a_struct_entry_without_predicates_takes_its_struct_regs() {
    let mut nodemap = nodemap(STRUCT_ENTRY_PREDICATES_XML);
    let io = MemIo::default();
    io.device_sets(0x800, &1u32.to_le_bytes());
    assert!(!nodemap.is_available("Shared", &io).unwrap());
    assert!(matches!(
        nodemap.set_integer("Shared", 1, &io),
        Err(GenApiError::Unavailable(_))
    ));
    io.device_sets(0x800, &3u32.to_le_bytes());
    assert!(nodemap.is_available("Shared", &io).unwrap());
    nodemap.set_integer("Shared", 1, &io).expect("write");
}

// ── Availability through <pValue> ───────────────────────────────────────────

/// A feature over a register the device reports unavailable, such as
/// `DeviceVendorName` over its register: the predicates sit on the register, the feature declares
/// none. A node's access combines with that of the node it takes its value
/// from, so the feature is unavailable too.
const CHAINED_AVAILABILITY_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="Inq0"><Value>0</Value></Integer>
  <Integer Name="Inq1"><Value>1</Value></Integer>
  <Integer Name="Level"><pValue>LevelReg</pValue></Integer>
  <IntReg Name="LevelReg">
    <pIsImplemented>Impl</pIsImplemented><pIsAvailable>Avail</pIsAvailable>
    <Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess>
  </IntReg>
  <Integer Name="Impl"><pValue>ImplReg</pValue></Integer>
  <Integer Name="Avail"><pValue>AvailReg</pValue></Integer>
  <IntReg Name="ImplReg"><Address>0x800</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Cachable>NoCache</Cachable><Endianess>LittleEndian</Endianess></IntReg>
  <IntReg Name="AvailReg"><Address>0x804</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Cachable>NoCache</Cachable><Endianess>LittleEndian</Endianess></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

#[test]
fn a_feature_over_an_unavailable_register_is_unavailable() {
    let mut nodemap = nodemap(CHAINED_AVAILABILITY_XML);
    let io = MemIo::default();

    // Not implemented: the register's `pIsImplemented` reads 0.
    assert!(!nodemap.is_implemented("Level", &io).unwrap());
    assert!(!nodemap.is_available("Level", &io).unwrap());

    // Implemented, not available.
    io.device_sets(0x800, &1u32.to_le_bytes());
    assert!(nodemap.is_implemented("Level", &io).unwrap());
    assert!(!nodemap.is_available("Level", &io).unwrap());
    let state = nodemap.feature_state("Level", &io).expect("state");
    assert!(state.is_implemented && !state.is_available);
    assert!(matches!(
        nodemap.set_integer("Level", 5, &io),
        Err(GenApiError::Unavailable(_))
    ));
    assert!(io.writes().is_empty(), "{:?}", io.writes());

    // Available.
    io.device_sets(0x804, &1u32.to_le_bytes());
    assert!(nodemap.is_available("Level", &io).unwrap());
    nodemap.set_integer("Level", 5, &io).expect("write");
    assert_eq!(io.writes_to(0x100), vec![5u32.to_le_bytes().to_vec()]);
}

// ── Locks through <pValue> ──────────────────────────────────────────────────

/// `ExposureTimeAbs` of the Basler acA1600-20gm (`Basler_acA1600_20gm.xml`),
/// documentation and `<pInvalidator>`s left out: the feature (`:2133`) goes
/// through a converter (`:19810`) to `ExposureTimeRaw` (`:2119`), and only that
/// one declares predicates. Its three inquiry bits share a register (`:11577`,
/// `:11589`, `:11655`).
const CHAINED_LOCK_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="0" SchemaSubMinorVersion="1">
  <Integer Name="ExposureTimeRaw" NameSpace="Standard">
    <pIsImplemented>ExposureTimeRaw_InqPresenceFao</pIsImplemented>
    <pIsAvailable>ExposureTimeRaw_InqAvailableFao</pIsAvailable>
    <pIsLocked>ExposureTimeRaw_InqLockedFao</pIsLocked>
    <Streamable>Yes</Streamable>
    <pValue>ExposureTimeRaw_CtrlValueFao</pValue>
    <pMin>ExposureTimeRaw_InqMinFao</pMin>
    <pMax>ExposureTimeRaw_InqMaxFao</pMax>
    <pInc>ExposureTimeRaw_InqIncFao</pInc>
    <Representation>Linear</Representation>
  </Integer>
  <Float Name="ExposureTimeAbs" NameSpace="Standard">
    <pValue>ExposureTimeAbs_CtrlValueFao</pValue>
    <Unit>us</Unit>
    <Representation>Linear</Representation>
  </Float>
  <Converter Name="ExposureTimeAbs_CtrlValueFao">
    <pVariable Name="TIMEBASE_ENA">TimeBase_ns_InqAvailableFao</pVariable>
    <pVariable Name="TIMEBASE">TimeBase_ns_ValueFao</pVariable>
    <FormulaTo>(TIMEBASE_ENA = 1)?(FROM * 1000 / TIMEBASE):(FROM)</FormulaTo>
    <FormulaFrom>(TIMEBASE_ENA = 1)?(TO * TIMEBASE / 1000):(TO)</FormulaFrom>
    <pValue>ExposureTimeRaw</pValue>
    <Slope>Increasing</Slope>
  </Converter>
  <MaskedIntReg Name="TimeBase_ns_InqAvailableFao"><Address>0x40440</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Bit>1</Bit><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></MaskedIntReg>
  <IntReg Name="TimeBase_ns_ValueFao"><Address>0x40448</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>
  <MaskedIntReg Name="ExposureTimeRaw_InqPresenceFao"><Address>0x40460</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Bit>0</Bit><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></MaskedIntReg>
  <MaskedIntReg Name="ExposureTimeRaw_InqAvailableFao"><Address>0x40460</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Bit>1</Bit><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></MaskedIntReg>
  <MaskedIntReg Name="ExposureTimeRaw_InqLockedFao"><Address>0x40460</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Bit>3</Bit><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></MaskedIntReg>
  <IntReg Name="ExposureTimeRaw_CtrlValueFao"><Address>0x40464</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Cachable>NoCache</Cachable><PollingTime>5000</PollingTime><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>
  <IntReg Name="ExposureTimeRaw_InqMinFao"><Address>0x40468</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>
  <IntReg Name="ExposureTimeRaw_InqMaxFao"><Address>0x4046c</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>
  <IntReg Name="ExposureTimeRaw_InqIncFao"><Address>0x40470</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

/// A big-endian register with these `<Bit>`s set, bit 0 being the highest.
fn be_bits(bits: &[u32]) -> Vec<u8> {
    be32(bits.iter().fold(0, |word, bit| word | 1 << (31 - bit)))
}

/// The camera of [`CHAINED_LOCK_XML`]: a raw exposure of 200 in steps of 1,
/// each `35000 / 1000` us, with the bits of `inquiry` set in the inquiry
/// register: 0 present, 1 available, 3 locked.
fn exposure_camera(inquiry: &[u32]) -> MemIo {
    MemIo::with(&[
        (0x40440, be_bits(&[1])),
        (0x40448, be32(35_000)),
        (0x40460, be_bits(inquiry)),
        (0x40464, be32(200)),
        (0x40468, be32(10)),
        (0x4046c, be32(1000)),
        (0x40470, be32(1)),
    ])
}

/// GA-59. The lock sits two nodes behind the feature: a write is refused, so
/// the feature is read-only, and still has its value.
#[test]
fn a_feature_over_a_locked_node_is_read_only() {
    let mut nodemap = nodemap(CHAINED_LOCK_XML);
    let io = exposure_camera(&[0, 1, 3]);
    for name in [
        "ExposureTimeAbs",
        "ExposureTimeAbs_CtrlValueFao",
        "ExposureTimeRaw",
    ] {
        let state = nodemap.feature_state(name, &io).expect(name);
        assert_eq!(state.access, Some(AccessMode::RO), "{name}");
        assert!(state.is_implemented && state.is_available, "{name}");
        assert_ne!(state.value, FeatureValue::None, "{name}");
        assert_eq!(
            nodemap.effective_access_mode(name, &io).expect(name),
            AccessMode::RO,
            "{name}"
        );
    }
    // The error names the node that is locked and the one that locks it.
    let err = nodemap
        .set_float("ExposureTimeAbs", 7000.0, &io)
        .expect_err("locked");
    assert!(
        matches!(&err, GenApiError::Locked { name, locked_by }
            if name == "ExposureTimeRaw" && locked_by == "ExposureTimeRaw_InqLockedFao"),
        "{err:?}"
    );
    assert!(io.writes().is_empty(), "{:?}", io.writes());

    // Not locked: writable, and the write arrives.
    let io = exposure_camera(&[0, 1]);
    nodemap.invalidate_all();
    let state = nodemap.feature_state("ExposureTimeAbs", &io).expect("free");
    assert_eq!(state.access, Some(AccessMode::RW));
    assert_eq!(state.value, FeatureValue::Float(7000.0));
    nodemap
        .set_float("ExposureTimeAbs", 3500.0, &io)
        .expect("write");
    assert_eq!(io.writes(), vec![(0x40464, be32(100))]);
}

/// A lock behind the feature that cannot be read is taken as locked, as the
/// feature's own is.
#[test]
fn an_unreadable_lock_behind_a_feature_locks_it() {
    let nodemap = nodemap(
        r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="Level"><pValue>LevelReg</pValue></Integer>
  <IntReg Name="LevelReg"><pIsLocked>LevelLock</pIsLocked><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <IntReg Name="LevelLock"><Address>0x104</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#,
    );
    let io = MemIo::default();
    io.unreadable.set(Some(0x104));
    let state = nodemap.feature_state("Level", &io).expect("state");
    assert_eq!(state.access, Some(AccessMode::RO));
    assert_eq!(state.value, FeatureValue::Integer(0));
    assert!(nodemap.effective_access_mode("Level", &io).is_err());
}

/// The lock is met before the write starts: a `<pValueCopy>` declared before
/// the locked `<pValue>` is not written either (§2.8.5 has them written in
/// document order).
#[test]
fn a_locked_value_reaches_no_copy_declared_before_it() {
    let mut nodemap = nodemap(
        r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="Level"><pValueCopy>Shadow</pValueCopy><pValue>LevelReg</pValue></Integer>
  <IntReg Name="LevelReg"><pIsLocked>LevelLock</pIsLocked><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <Integer Name="LevelLock"><Value>1</Value></Integer>
  <IntReg Name="Shadow"><Address>0x108</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#,
    );
    let io = MemIo::default();
    assert!(matches!(
        nodemap.set_integer("Level", 5, &io),
        Err(GenApiError::Locked { .. })
    ));
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

/// A save leaves out a feature that could not be restored now, and names the
/// lock behind it.
#[test]
fn a_save_leaves_out_a_feature_over_a_locked_node() {
    let xml = CHAINED_LOCK_XML.replace(
        r#"<Float Name="ExposureTimeAbs" NameSpace="Standard">"#,
        r#"<Float Name="ExposureTimeAbs" NameSpace="Standard"><Streamable>Yes</Streamable>"#,
    );
    let mut nodemap = nodemap(&xml);
    let saved = nodemap.save_configuration(&exposure_camera(&[0, 1, 3]));
    let omitted: Vec<_> = saved
        .omitted
        .iter()
        .map(|o| (o.feature.as_str(), o.reason.as_str()))
        .collect();
    let reason = "locked by ExposureTimeRaw_InqLockedFao";
    assert_eq!(
        omitted,
        [("ExposureTimeRaw", reason), ("ExposureTimeAbs", reason)]
    );
}

// ── Predicates of the node an index selects ─────────────────────────────────

/// GA-60. Multiplexers in the form of [`INDEXED_XML`]'s, over registers that
/// declare predicates. Written for the test: no node an index selects in the
/// corpus declares one. `0x800` holds the index, `0x804` a predicate bit each.
const INDEXED_PREDICATES_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <IntReg Name="Selector"><Address>0x800</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Cachable>NoCache</Cachable><Endianess>BigEndian</Endianess></IntReg>
  <MaskedIntReg Name="Present"><Address>0x804</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Cachable>NoCache</Cachable><Bit>0</Bit><Endianess>BigEndian</Endianess></MaskedIntReg>
  <MaskedIntReg Name="Usable"><Address>0x804</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Cachable>NoCache</Cachable><Bit>1</Bit><Endianess>BigEndian</Endianess></MaskedIntReg>
  <MaskedIntReg Name="Locked"><Address>0x804</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Cachable>NoCache</Cachable><Bit>2</Bit><Endianess>BigEndian</Endianess></MaskedIntReg>
  <Integer Name="Front"><pValue>Count</pValue></Integer>
  <Integer Name="Count">
    <pIndex>Selector</pIndex>
    <pValueIndexed Index="0">CountFree</pValueIndexed>
    <pValueDefault>CountGated</pValueDefault>
  </Integer>
  <IntReg Name="CountFree"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>BigEndian</Endianess></IntReg>
  <Integer Name="CountGated"><pValue>CountGatedReg</pValue></Integer>
  <IntReg Name="CountGatedReg">
    <pIsImplemented>Present</pIsImplemented><pIsAvailable>Usable</pIsAvailable><pIsLocked>Locked</pIsLocked>
    <Address>0x104</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>BigEndian</Endianess>
  </IntReg>
  <Float Name="Ratio">
    <pIndex>Selector</pIndex>
    <pValueIndexed Index="1">RatioGated</pValueIndexed>
    <pValueDefault>RatioFree</pValueDefault>
  </Float>
  <FloatReg Name="RatioFree"><Address>0x200</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>BigEndian</Endianess></FloatReg>
  <FloatReg Name="RatioGated">
    <pIsImplemented>Present</pIsImplemented><pIsAvailable>Usable</pIsAvailable><pIsLocked>Locked</pIsLocked>
    <Address>0x204</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>BigEndian</Endianess>
  </FloatReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

fn write_one(nodemap: &mut NodeMap, name: &str, io: &MemIo) -> Result<(), GenApiError> {
    match name {
        "Ratio" => nodemap.set_float(name, 1.0, io),
        _ => nodemap.set_integer(name, 1, io),
    }
}

#[test]
fn an_indexed_value_is_as_usable_as_the_node_it_selects() {
    let mut nodemap = nodemap(INDEXED_PREDICATES_XML);
    let io = MemIo::default();
    for name in ["Front", "Count", "Ratio"] {
        // Index 0 selects a register without predicates.
        io.device_sets(0x800, &be32(0));
        io.device_sets(0x804, &be32(0));
        let state = nodemap.feature_state(name, &io).expect(name);
        assert!(state.is_available, "{name}");
        assert_eq!(state.access, Some(AccessMode::RW), "{name}");

        // Index 1 selects the other: not there, then not available. The
        // feature itself stays implemented, as another index may serve it.
        io.device_sets(0x800, &be32(1));
        for inquiry in [&[1], &[0]] {
            io.device_sets(0x804, &be_bits(inquiry));
            io.reads.borrow_mut().clear();
            let state = nodemap.feature_state(name, &io).expect(name);
            assert!(state.is_implemented && !state.is_available, "{name}");
            assert_eq!(state.access, Some(AccessMode::RO), "{name}");
            assert_eq!(state.value, FeatureValue::None, "{name}");
            assert_eq!(io.reads_of(0x800), 1, "{name}: the index is read once");
            assert_eq!(io.reads_of(0x104) + io.reads_of(0x204), 0, "{name}");
            assert!(nodemap.is_implemented(name, &io).unwrap(), "{name}");
            assert!(!nodemap.is_available(name, &io).unwrap(), "{name}");
            let err = write_one(&mut nodemap, name, &io).expect_err(name);
            assert!(
                matches!(&err, GenApiError::Unavailable(n) if n == name),
                "{err:?}"
            );
        }

        // Available but locked.
        io.device_sets(0x804, &be_bits(&[0, 1, 2]));
        let state = nodemap.feature_state(name, &io).expect(name);
        assert!(state.is_available, "{name}");
        assert_eq!(state.access, Some(AccessMode::RO), "{name}");
        assert_eq!(
            nodemap.effective_access_mode(name, &io).unwrap(),
            AccessMode::RO,
            "{name}"
        );
        let err = write_one(&mut nodemap, name, &io).expect_err(name);
        assert!(matches!(err, GenApiError::Locked { .. }), "{err:?}");
        assert!(io.writes().is_empty(), "{:?}", io.writes());

        // Usable.
        io.device_sets(0x804, &be_bits(&[0, 1]));
        let state = nodemap.feature_state(name, &io).expect(name);
        assert_eq!(state.access, Some(AccessMode::RW), "{name}");
        write_one(&mut nodemap, name, &io).expect(name);
        assert_eq!(io.writes().len(), 1, "{:?}", io.writes());
        io.writes.borrow_mut().clear();
    }
}

/// An index that cannot be read is no predicate: the value cannot be read, and
/// that is an error, not an unavailable feature.
#[test]
fn an_unreadable_index_is_an_error_not_unavailability() {
    let mut nodemap = nodemap(INDEXED_PREDICATES_XML);
    let io = MemIo::default();
    io.unreadable.set(Some(0x800));
    assert!(nodemap.feature_state("Count", &io).is_err());
    assert!(nodemap.is_available("Count", &io).is_err());
    assert!(nodemap.set_integer("Count", 1, &io).is_err());
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

// ── An enumeration as an index ──────────────────────────────────────────────

/// A selector declared as an `<Enumeration>` indexes both a register address
/// and a table of values, as the timing selector of a frame grabber does. The
/// entries' values are not the entry positions.
const ENUM_INDEX_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Enumeration Name="Selector">
    <EnumEntry Name="First"><Value>1</Value></EnumEntry>
    <EnumEntry Name="Third"><Value>3</Value></EnumEntry>
    <pValue>SelectorReg</pValue>
  </Enumeration>
  <IntReg Name="SelectorReg"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></IntReg>
  <IntReg Name="PerSelector"><Address>0x400</Address><pIndex Offset="4">Selector</pIndex><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></IntReg>
  <Integer Name="Indexed">
    <pIndex>Selector</pIndex>
    <ValueIndexed Index="1">10</ValueIndexed>
    <ValueIndexed Index="3">30</ValueIndexed>
    <ValueDefault>-1</ValueDefault>
  </Integer>
  <Port Name="Device"/>
</RegisterDescription>"#;

#[test]
fn an_enumeration_can_index_a_register_address() {
    let mut nodemap = nodemap(ENUM_INDEX_XML);
    let io = MemIo::with(&[
        (0x100, 3u32.to_le_bytes().to_vec()),
        (0x404, 11u32.to_le_bytes().to_vec()),
        (0x40C, 33u32.to_le_bytes().to_vec()),
    ]);
    assert_eq!(nodemap.get_integer("PerSelector", &io).expect("Third"), 33);
    nodemap.set_enum("Selector", "First", &io).expect("First");
    assert_eq!(nodemap.get_integer("PerSelector", &io).expect("First"), 11);
    nodemap.set_integer("PerSelector", 12, &io).expect("write");
    assert_eq!(io.writes_to(0x404), vec![12u32.to_le_bytes().to_vec()]);
}

#[test]
fn an_enumeration_can_index_a_table_of_values() {
    let mut nodemap = nodemap(ENUM_INDEX_XML);
    let io = MemIo::with(&[(0x100, 3u32.to_le_bytes().to_vec())]);
    assert_eq!(nodemap.get_integer("Indexed", &io).expect("Third"), 30);
    nodemap.set_enum("Selector", "First", &io).expect("First");
    assert_eq!(nodemap.get_integer("Indexed", &io).expect("First"), 10);
}

/// Only a reference is relaxed: asking an enumeration for its integer
/// through the public getter stays a type error.
#[test]
fn an_enumeration_is_still_not_an_integer_feature() {
    let nodemap = nodemap(ENUM_INDEX_XML);
    let io = MemIo::default();
    assert!(nodemap.get_integer("Selector", &io).is_err());
}

// ── A feature over an enumeration ───────────────────────────────────────────

/// The trigger block of The Imaging Source DMK 33GP2000e and 33GX174
/// (`TIS_DMK_33GP2000e.xml`, `TIS_dmk_33GX174.xml`, both a single line): a
/// `<Boolean>` over an `<Enumeration>`, twice, the second locked while the
/// trigger is off.
const BOOLEAN_OVER_ENUM_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="1">
  <Boolean Name="VCDTriggerEnable" NameSpace="Custom"><pValue>TriggerMode</pValue></Boolean>
  <Boolean Name="VCDTriggerPolarity" NameSpace="Custom"><pIsLocked>VCDTriggerSubElementLocked</pIsLocked><pValue>TriggerActivation</pValue></Boolean>
  <IntSwissKnife Name="VCDTriggerSubElementLocked"><pVariable Name="T">TriggerMode</pVariable><Formula>(T = 0) ? 1 : 0</Formula></IntSwissKnife>
  <Enumeration Name="TriggerMode">
    <EnumEntry Name="Off"><Value>0</Value></EnumEntry>
    <EnumEntry Name="On"><Value>1</Value></EnumEntry>
    <pValue>TriggerModeRegister</pValue>
  </Enumeration>
  <Enumeration Name="TriggerActivation">
    <EnumEntry Name="RisingEdge"><Value>1</Value></EnumEntry>
    <EnumEntry Name="FallingEdge"><Value>0</Value></EnumEntry>
    <pValue>TriggerPolarityRegister</pValue>
  </Enumeration>
  <IntReg Name="TriggerModeRegister"><Address>0xFF000030</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>
  <IntReg Name="TriggerPolarityRegister"><Address>0xFF000050</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

/// The value behind `<pValue>` is the enumeration's current entry's: no
/// `<OnValue>` is declared, so 1 is on and 0 is off.
#[test]
fn a_boolean_over_an_enumeration_reads_its_entrys_value() {
    let nodemap = nodemap(BOOLEAN_OVER_ENUM_XML);
    let io = MemIo::with(&[(0xFF00_0030, be32(1)), (0xFF00_0050, be32(0))]);
    assert!(nodemap.get_bool("VCDTriggerEnable", &io).expect("On"));
    assert!(
        !nodemap
            .get_bool("VCDTriggerPolarity", &io)
            .expect("Falling")
    );
    let state = nodemap
        .feature_state("VCDTriggerEnable", &io)
        .expect("state");
    assert_eq!(state.value, FeatureValue::Boolean(true));
}

/// Writing one selects the entry with that value, and the feature follows an
/// entry written by name.
#[test]
fn a_boolean_over_an_enumeration_selects_the_entry_with_its_value() {
    let mut nodemap = nodemap(BOOLEAN_OVER_ENUM_XML);
    let io = MemIo::default();
    assert!(matches!(
        nodemap.set_bool("VCDTriggerPolarity", true, &io),
        Err(GenApiError::Locked { .. })
    ));
    nodemap.set_bool("VCDTriggerEnable", true, &io).expect("on");
    assert_eq!(io.writes_to(0xFF00_0030), vec![be32(1)]);
    assert_eq!(nodemap.get_enum("TriggerMode", &io).expect("mode"), "On");
    nodemap
        .set_bool("VCDTriggerPolarity", true, &io)
        .expect("rising");
    assert_eq!(io.writes_to(0xFF00_0050), vec![be32(1)]);

    nodemap.set_enum("TriggerMode", "Off", &io).expect("off");
    assert!(!nodemap.get_bool("VCDTriggerEnable", &io).expect("off"));
}

/// The deprecated names of the Micro-Epsilon scanCONTROL
/// (`MicroEpsilon_scanCONTROL_850050.xml:2924`, `:3067` and `:3082`), each an
/// `<Enumeration>` over the current one (`:3`, `:542`, `:565`): one over a
/// register, two over an entry the document fixes, read-only.
const ENUM_OVER_ENUM_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Enumeration Name="GevDeviceClass">
    <EnumEntry Name="Transmitter"><Value>0</Value></EnumEntry>
    <EnumEntry Name="Receiver"><Value>1</Value></EnumEntry>
    <EnumEntry Name="Transceiver"><Value>2</Value></EnumEntry>
    <EnumEntry Name="Peripheral"><Value>3</Value></EnumEntry>
    <pValue>DeviceType</pValue>
  </Enumeration>
  <Enumeration Name="DeviceType">
    <EnumEntry Name="Transmitter"><Value>0</Value></EnumEntry>
    <EnumEntry Name="Receiver"><Value>1</Value></EnumEntry>
    <EnumEntry Name="Transceiver"><Value>2</Value></EnumEntry>
    <EnumEntry Name="Peripheral"><Value>3</Value></EnumEntry>
    <pValue>DeviceTypeReg</pValue>
  </Enumeration>
  <MaskedIntReg Name="DeviceTypeReg"><Address>0x4</Address><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Cachable>WriteThrough</Cachable><LSB>3</LSB><MSB>1</MSB><Endianess>BigEndian</Endianess></MaskedIntReg>
  <Enumeration Name="GevSCPDirection">
    <EnumEntry Name="Transmitter"><Value>0</Value></EnumEntry>
    <EnumEntry Name="Receiver"><Value>1</Value></EnumEntry>
    <pValue>DeviceStreamChannelType</pValue>
  </Enumeration>
  <Enumeration Name="DeviceStreamChannelType">
    <ImposedAccessMode>RO</ImposedAccessMode>
    <EnumEntry Name="Transmitter"><Value>0</Value></EnumEntry>
    <EnumEntry Name="Receiver"><Value>1</Value></EnumEntry>
    <Value>0</Value>
  </Enumeration>
  <Enumeration Name="GevSCPSBigEndian">
    <EnumEntry Name="Big"><Value>0</Value></EnumEntry>
    <EnumEntry Name="Little"><Value>1</Value></EnumEntry>
    <pValue>DeviceStreamChannelEndianness</pValue>
  </Enumeration>
  <Enumeration Name="DeviceStreamChannelEndianness">
    <ImposedAccessMode>RO</ImposedAccessMode>
    <EnumEntry Name="Big"><Value>0</Value></EnumEntry>
    <EnumEntry Name="Little"><Value>1</Value></EnumEntry>
    <Value>1</Value>
  </Enumeration>
  <Port Name="Device"/>
</RegisterDescription>"#;

#[test]
fn an_enumeration_over_an_enumeration_reads_its_entry() {
    let mut nodemap = nodemap(ENUM_OVER_ENUM_XML);
    // Bits 1 to 3 of a big-endian register, counted from the top: 0b010.
    let io = MemIo::with(&[(0x4, be32(0x2000_0000))]);
    let read = |name: &str| nodemap.get_enum(name, &io).expect(name);
    assert_eq!(read("GevDeviceClass"), "Transceiver");
    assert_eq!(read("GevSCPDirection"), "Transmitter");
    assert_eq!(read("GevSCPSBigEndian"), "Little");
    // The enumeration behind is read-only, and keeps its entry.
    assert!(matches!(
        nodemap.set_enum("GevSCPSBigEndian", "Big", &io),
        Err(GenApiError::Access { .. })
    ));
    assert_eq!(
        nodemap.get_enum("GevSCPSBigEndian", &io).expect("still"),
        "Little"
    );
}

/// `aravis_genicam.xml:105` and `:436`: a `<Converter>` over an
/// `<Enumeration>` with an entry that is not available. `<FormulaTo>` turns
/// `v` into `4 + v`.
const CONVERTER_OVER_ENUM_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Converter Name="ConverterEnumeration"><FormulaTo> 4 + FROM</FormulaTo><FormulaFrom> 4 + TO</FormulaFrom><pValue>Enumeration</pValue></Converter>
  <Integer Name="IntegerEnumeration"><pValue>Enumeration</pValue></Integer>
  <Enumeration Name="Enumeration">
    <EnumEntry Name="Entry0"><Value>0</Value></EnumEntry>
    <EnumEntry Name="Entry1"><Value>1</Value></EnumEntry>
    <EnumEntry Name="EntryNotAvailable"><pIsAvailable>NotAvailable</pIsAvailable><Value>2</Value></EnumEntry>
    <pValue>EnumerationValue</pValue>
  </Enumeration>
  <Integer Name="NotAvailable"><Value>0</Value></Integer>
  <Integer Name="EnumerationValue"><Value>0</Value></Integer>
</RegisterDescription>"#;

/// A number written over an enumeration must be an entry's, and one that can
/// be selected now. `IntegerEnumeration` is ours; the document has no such
/// node.
#[test]
fn a_number_written_over_an_enumeration_selects_an_available_entry() {
    let mut nodemap = nodemap(CONVERTER_OVER_ENUM_XML);
    let io = MemIo::default();
    let entry = |nodemap: &NodeMap| nodemap.get_enum("Enumeration", &io).expect("entry");

    nodemap
        .set_float("ConverterEnumeration", -3.0, &io)
        .expect("4 - 3 = 1");
    assert_eq!(entry(&nodemap), "Entry1");
    nodemap
        .set_integer("IntegerEnumeration", 0, &io)
        .expect("0");
    assert_eq!(entry(&nodemap), "Entry0");

    assert!(matches!(
        nodemap.set_integer("IntegerEnumeration", 2, &io),
        Err(GenApiError::EnumEntryUnavailable { .. })
    ));
    assert!(matches!(
        nodemap.set_integer("IntegerEnumeration", 7, &io),
        Err(GenApiError::EnumValueUnknown { value: 7, .. })
    ));
    assert_eq!(entry(&nodemap), "Entry0");
}

/// Malformed: enumerations that take their value from each other. No document
/// does this; it must be an error, not a stack overflow.
#[test]
fn a_reference_cycle_through_an_enumeration_is_an_error() {
    let mut nodemap = nodemap(
        r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Enumeration Name="A"><EnumEntry Name="On"><Value>1</Value></EnumEntry><pValue>B</pValue></Enumeration>
  <Enumeration Name="B"><EnumEntry Name="On"><Value>1</Value></EnumEntry><pValue>A</pValue></Enumeration>
  <Integer Name="I"><pValue>E</pValue></Integer>
  <Enumeration Name="E"><EnumEntry Name="On"><Value>1</Value></EnumEntry><pValue>I</pValue></Enumeration>
</RegisterDescription>"#,
    );
    let io = MemIo::default();
    for name in ["A", "E"] {
        let err = nodemap.get_enum(name, &io).expect_err(name);
        assert!(err.to_string().contains("cyclic"), "{err}");
        let err = nodemap.set_enum(name, "On", &io).expect_err(name);
        assert!(err.to_string().contains("cyclic"), "{err}");
    }
    assert!(nodemap.get_integer("I", &io).is_err());
}

/// Malformed: an entry's value comes from a register the same enumeration
/// indexes, so reading the enumeration needs its own value.
#[test]
fn an_entry_value_indexed_by_its_own_enumeration_is_an_error() {
    let nodemap = nodemap(
        r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Enumeration Name="Mode"><EnumEntry Name="Only"><pValue>ModeValue</pValue></EnumEntry><pValue>ModeReg</pValue></Enumeration>
  <IntReg Name="ModeReg"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>BigEndian</Endianess></IntReg>
  <IntReg Name="ModeValue"><Address>0x200</Address><pIndex Offset="4">Mode</pIndex><Length>4</Length><AccessMode>RO</AccessMode><pPort>Device</pPort><Endianess>BigEndian</Endianess></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#,
    );
    let err = nodemap
        .get_enum("Mode", &MemIo::default())
        .expect_err("needs its own value");
    assert!(err.to_string().contains("cyclic"), "{err}");
}

/// Malformed, as no document is: floats and strings that take their value from
/// each other, directly, through a converter, a formula or an index (GA-61).
const VALUE_CYCLES_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Float Name="A"><pValue>B</pValue></Float>
  <Float Name="B"><pValue>A</pValue></Float>
  <Float Name="Self"><pValue>Self</pValue></Float>
  <Float Name="Scaled"><pValue>Scale</pValue></Float>
  <Converter Name="Scale"><FormulaTo>FROM</FormulaTo><FormulaFrom>TO</FormulaFrom><pValue>Scaled</pValue></Converter>
  <Float Name="Computed"><pValue>Formula</pValue></Float>
  <SwissKnife Name="Formula"><pVariable Name="V">Computed</pVariable><Formula>V + 1</Formula></SwissKnife>
  <Integer Name="Zero"><Value>0</Value></Integer>
  <Float Name="Indexed"><pIndex>Zero</pIndex><pValueIndexed Index="0">Back</pValueIndexed><ValueDefault>1</ValueDefault></Float>
  <Float Name="Back"><pValue>Indexed</pValue></Float>
  <Float Name="Bounded"><Value>0</Value><pMax>A</pMax></Float>
  <String Name="S"><pValue>T</pValue></String>
  <String Name="T"><pValue>S</pValue></String>
  <String Name="Own"><pValue>Own</pValue></String>
</RegisterDescription>"#;

fn is_cycle(err: &GenApiError) -> bool {
    matches!(
        err,
        GenApiError::ExprEval {
            source: EvalError::Cycle(_),
            ..
        }
    )
}

/// Reading or writing one is an error, not a stack overflow, and leaves
/// nothing behind that fails a later read.
#[test]
fn a_float_that_needs_its_own_value_is_an_error() {
    let mut nodemap = nodemap(VALUE_CYCLES_XML);
    let io = MemIo::default();
    for name in [
        "A", "B", "Self", "Scaled", "Scale", "Computed", "Formula", "Indexed", "Back",
    ] {
        let err = nodemap.get_float(name, &io).expect_err(name);
        assert!(is_cycle(&err), "{name}: {err:?}");
        let err = nodemap.feature_state(name, &io).expect_err(name);
        assert!(is_cycle(&err), "{name}: {err:?}");
    }
    for name in ["A", "Self", "Scaled", "Scale", "Indexed", "Bounded"] {
        let err = nodemap.set_float(name, 1.0, &io).expect_err(name);
        assert!(is_cycle(&err), "{name}: {err:?}");
    }
    assert_eq!(nodemap.get_float("Bounded", &io).expect("a constant"), 0.0);
}

#[test]
fn a_string_that_needs_its_own_value_is_an_error() {
    let mut nodemap = nodemap(VALUE_CYCLES_XML);
    let io = MemIo::default();
    for name in ["S", "T", "Own"] {
        let err = nodemap.get_string(name, &io).expect_err(name);
        assert!(is_cycle(&err), "{name}: {err:?}");
        let err = nodemap.set_string(name, "x", &io).expect_err(name);
        assert!(is_cycle(&err), "{name}: {err:?}");
    }
}

// ── <pValueCopy> ────────────────────────────────────────────────────────────

/// An `<Integer>` over `GainReg` that copies every write to two shadow
/// registers (GA-51): a shape found in the descriptions of shipping cameras
/// and frame grabbers.
const VALUE_COPY_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="Gain">
    <pValue>GainReg</pValue>
    <pValueCopy>ShadowA</pValueCopy>
    <pValueCopy>ShadowB</pValueCopy>
  </Integer>
  <IntReg Name="GainReg"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>LittleEndian</Endianess></IntReg>
  <IntReg Name="ShadowA"><Address>0x200</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>LittleEndian</Endianess></IntReg>
  <IntReg Name="ShadowB"><Address>0x204</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>LittleEndian</Endianess></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

/// GenICam Standard v2.1.1 §2.8.5: "SetValue writes to the pValue and the
/// pValueCopy sub-nodes in the order in which they are given."
#[test]
fn an_integer_write_reaches_its_value_and_every_copy_in_order() {
    let mut nodemap = nodemap(VALUE_COPY_XML);
    let io = MemIo::default();
    nodemap.set_integer("Gain", 77, &io).expect("write");
    assert_eq!(
        io.writes(),
        vec![
            (0x100, 77u32.to_le_bytes().to_vec()),
            (0x200, 77u32.to_le_bytes().to_vec()),
            (0x204, 77u32.to_le_bytes().to_vec()),
        ]
    );
    assert!(nodemap.ignored().is_empty(), "{:?}", nodemap.ignored());
}

/// A copy is written only after its node is: a refused write reaches nothing.
#[test]
fn a_refused_write_is_not_copied() {
    let mut nodemap = nodemap(
        r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="Gain"><pValue>GainReg</pValue><pValueCopy>Shadow</pValueCopy><Max>10</Max></Integer>
  <IntReg Name="GainReg"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <IntReg Name="Shadow"><Address>0x200</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#,
    );
    let io = MemIo::default();
    assert!(nodemap.set_integer("Gain", 11, &io).is_err());
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

/// An enumeration copies its entry's integer value, a boolean its on or off
/// value, a float its value.
#[test]
fn enumerations_booleans_and_floats_copy_their_writes() {
    let mut nodemap = nodemap(
        r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Enumeration Name="Mode"><EnumEntry Name="Off"><Value>0</Value></EnumEntry><EnumEntry Name="On"><Value>5</Value></EnumEntry><pValue>ModeReg</pValue><pValueCopy>ModeShadow</pValueCopy></Enumeration>
  <Boolean Name="Flag"><pValue>FlagReg</pValue><OnValue>3</OnValue><OffValue>2</OffValue><pValueCopy>FlagShadow</pValueCopy></Boolean>
  <Float Name="Level"><pValue>LevelReg</pValue><pValueCopy>LevelShadow</pValueCopy></Float>
  <IntReg Name="ModeReg"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></IntReg>
  <IntReg Name="ModeShadow"><Address>0x104</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></IntReg>
  <IntReg Name="FlagReg"><Address>0x108</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></IntReg>
  <IntReg Name="FlagShadow"><Address>0x10C</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></IntReg>
  <FloatReg Name="LevelReg"><Address>0x110</Address><Length>8</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></FloatReg>
  <FloatReg Name="LevelShadow"><Address>0x118</Address><Length>8</Length><AccessMode>RW</AccessMode><pPort>Device</pPort><Endianess>LittleEndian</Endianess></FloatReg>
  <Port Name="Device"/>
</RegisterDescription>"#,
    );
    let io = MemIo::default();
    nodemap.set_enum("Mode", "On", &io).expect("enum");
    nodemap.set_bool("Flag", false, &io).expect("bool");
    nodemap.set_float("Level", 2.5, &io).expect("float");
    assert_eq!(
        io.writes(),
        vec![
            (0x100, 5u32.to_le_bytes().to_vec()),
            (0x104, 5u32.to_le_bytes().to_vec()),
            (0x108, 2u32.to_le_bytes().to_vec()),
            (0x10C, 2u32.to_le_bytes().to_vec()),
            (0x110, 2.5f64.to_le_bytes().to_vec()),
            (0x118, 2.5f64.to_le_bytes().to_vec()),
        ]
    );
}

/// `ActionDeviceKey` as the TIS DMK 33GP2000e and 33GX174 declare it: the
/// copy to the register stands before the `<pValue>`, a floating integer.
const COPY_BEFORE_VALUE_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="ActionDeviceKey"><pValueCopy>ActionDeviceKeyRegister</pValueCopy><pValue>ActionDeviceKeyValue</pValue><Representation>HexNumber</Representation></Integer>
  <Integer Name="ActionDeviceKeyValue"><Value>0</Value></Integer>
  <IntReg Name="ActionDeviceKeyRegister"><Address>0x0000090C</Address><Length>4</Length><AccessMode>WO</AccessMode><pPort>Device</pPort><Sign>Unsigned</Sign><Endianess>BigEndian</Endianess></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

/// The TIS key reaches its register and reads back. The register is written
/// first, so a key the camera refuses is not kept as if it had taken it.
#[test]
fn a_copy_declared_before_the_value_is_written_before_it() {
    let mut nodemap = nodemap(COPY_BEFORE_VALUE_XML);
    let io = MemIo::default();
    nodemap
        .set_integer("ActionDeviceKey", 0x1234, &io)
        .expect("write");
    assert_eq!(io.writes(), vec![(0x90C, be32(0x1234))]);
    assert_eq!(
        nodemap.get_integer("ActionDeviceKey", &io).expect("read"),
        0x1234
    );

    io.refused.set(Some(0x90C));
    let err = nodemap
        .set_integer("ActionDeviceKey", 0x5678, &io)
        .expect_err("the copy is refused");
    assert!(matches!(err, GenApiError::Io(_)), "{err}");
    assert_eq!(
        nodemap.get_integer("ActionDeviceKey", &io).expect("read"),
        0x1234
    );
}

/// The TIS order (copy, then `<pValue>`) with one more copy after it, over
/// registers so that each write is seen: one feature of each kind.
const COPIES_AROUND_VALUE_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="Int"><pValueCopy>Before</pValueCopy><pValue>Own</pValue><pValueCopy>After</pValueCopy><Max>10</Max></Integer>
  <Integer Name="ReadOnlyInt"><pValueCopy>Before</pValueCopy><pValue>Own</pValue><ImposedAccessMode>RO</ImposedAccessMode></Integer>
  <Boolean Name="Bool"><pValueCopy>Before</pValueCopy><pValue>Own</pValue><pValueCopy>After</pValueCopy></Boolean>
  <Enumeration Name="Enum"><EnumEntry Name="One"><Value>1</Value></EnumEntry><EnumEntry Name="Two"><pIsAvailable>Never</pIsAvailable><Value>2</Value></EnumEntry><pValueCopy>Before</pValueCopy><pValue>Own</pValue><pValueCopy>After</pValueCopy></Enumeration>
  <Float Name="Float"><pValueCopy>Before</pValueCopy><pValue>OwnFloat</pValue><pValueCopy>After</pValueCopy><Max>10</Max></Float>
  <Integer Name="Never"><Value>0</Value></Integer>
  <IntReg Name="Before"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <IntReg Name="Own"><Address>0x200</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <FloatReg Name="OwnFloat"><Address>0x200</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></FloatReg>
  <IntReg Name="After"><Address>0x300</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

/// §2.8.5: "in the order in which they are given", whatever the kind of the
/// node that declares them.
#[test]
fn copies_are_written_around_the_value_in_document_order() {
    let mut nodemap = nodemap(COPIES_AROUND_VALUE_XML);
    let order = |own: Vec<u8>| vec![(0x100, be32(1)), (0x200, own), (0x300, be32(1))];

    let io = MemIo::default();
    nodemap.set_integer("Int", 1, &io).expect("integer");
    assert_eq!(io.writes(), order(be32(1)));

    let io = MemIo::default();
    nodemap.set_bool("Bool", true, &io).expect("boolean");
    assert_eq!(io.writes(), order(be32(1)));

    let io = MemIo::default();
    nodemap.set_enum("Enum", "One", &io).expect("enumeration");
    assert_eq!(io.writes(), order(be32(1)));

    let io = MemIo::default();
    nodemap.set_float("Float", 1.0, &io).expect("float");
    assert_eq!(io.writes(), order(1.0f32.to_be_bytes().to_vec()));
}

/// A write that fails is returned, and those after it are not made.
#[test]
fn a_failed_write_stops_those_after_it() {
    for (refused, reached) in [
        (0x100, vec![]),
        (0x200, vec![0x100]),
        (0x300, vec![0x100, 0x200]),
    ] {
        let mut nodemap = nodemap(COPIES_AROUND_VALUE_XML);
        let io = MemIo::default();
        io.refused.set(Some(refused));
        let err = nodemap.set_integer("Int", 1, &io).expect_err("refused");
        assert!(matches!(err, GenApiError::Io(_)), "{err}");
        let written: Vec<u64> = io.writes().into_iter().map(|(addr, _)| addr).collect();
        assert_eq!(written, reached, "refused {refused:#x}");
    }
}

/// The node's own restrictions are checked before the first write, which may
/// be a copy's.
#[test]
fn a_refused_value_reaches_no_copy_declared_before_the_value() {
    let mut nodemap = nodemap(COPIES_AROUND_VALUE_XML);
    let io = MemIo::default();
    let refusals = [
        nodemap.set_integer("Int", 11, &io),
        nodemap.set_float("Float", 11.0, &io),
        nodemap.set_enum("Enum", "Two", &io),
        nodemap.set_integer("ReadOnlyInt", 1, &io),
    ];
    assert!(
        matches!(
            refusals,
            [
                Err(GenApiError::Range { .. }),
                Err(GenApiError::Range { .. }),
                Err(GenApiError::EnumEntryUnavailable { .. }),
                Err(GenApiError::Access { .. }),
            ]
        ),
        "{refusals:?}"
    );
    assert!(io.writes().is_empty(), "{:?}", io.writes());
}

/// One target of every kind a value can be written to. The corpus copies only
/// an integer to an `<IntReg>` (TIS DMK 33GP2000e); the standard restricts
/// neither side to one kind.
const COPY_KINDS_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="IntToFloat"><Value>0</Value><pValueCopy>FloatTarget</pValueCopy></Integer>
  <Integer Name="IntToBool"><Value>0</Value><pValueCopy>BoolTarget</pValueCopy></Integer>
  <Integer Name="IntToEnum"><Value>0</Value><pValueCopy>EnumTarget</pValueCopy></Integer>
  <Integer Name="IntToConverter"><Value>0</Value><pValueCopy>ConverterTarget</pValueCopy></Integer>
  <Float Name="FloatToInt"><Value>0</Value><pValueCopy>IntTarget</pValueCopy></Float>
  <Float Name="FloatToEnum"><Value>0</Value><pValueCopy>EnumTarget</pValueCopy></Float>
  <Boolean Name="BoolToBool"><Value>2</Value><OnValue>3</OnValue><OffValue>2</OffValue><pValueCopy>BoolTarget</pValueCopy></Boolean>
  <Boolean Name="BoolToFloat"><Value>2</Value><OnValue>3</OnValue><OffValue>2</OffValue><pValueCopy>FloatTarget</pValueCopy></Boolean>
  <Enumeration Name="EnumToEnum"><EnumEntry Name="Fast"><Value>7</Value></EnumEntry><Value>7</Value><pValueCopy>EnumTarget</pValueCopy></Enumeration>
  <FloatReg Name="FloatTarget"><Address>0x100</Address><Length>8</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></FloatReg>
  <Boolean Name="BoolTarget"><pValue>BoolReg</pValue><OnValue>5</OnValue><OffValue>4</OffValue></Boolean>
  <Enumeration Name="EnumTarget"><EnumEntry Name="Slow"><Value>1</Value></EnumEntry><EnumEntry Name="Quick"><Value>7</Value></EnumEntry><pValue>EnumReg</pValue></Enumeration>
  <Converter Name="ConverterTarget"><FormulaTo>FROM * 2</FormulaTo><FormulaFrom>TO / 2</FormulaFrom><pValue>IntTarget</pValue></Converter>
  <Converter Name="OverEnum"><FormulaTo>FROM + 1</FormulaTo><FormulaFrom>TO - 1</FormulaFrom><pValue>EnumTarget</pValue></Converter>
  <IntConverter Name="OverConverter"><FormulaTo>FROM + 1</FormulaTo><FormulaFrom>TO - 1</FormulaFrom><pValue>ConverterTarget</pValue></IntConverter>
  <IntReg Name="BoolReg"><Address>0x200</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <IntReg Name="EnumReg"><Address>0x300</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <IntReg Name="IntTarget"><Address>0x400</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

/// An integer reaches a float as that number.
#[test]
fn an_integer_is_copied_to_a_float() {
    let mut nodemap = nodemap(COPY_KINDS_XML);
    let io = MemIo::default();
    nodemap.set_integer("IntToFloat", 7, &io).expect("write");
    assert_eq!(io.writes(), vec![(0x100, 7.0f64.to_be_bytes().to_vec())]);
}

/// A float reaches an integer register rounded to the nearest integer, as
/// `set_float` rounds one for an `<IntConverter>`.
#[test]
fn a_float_is_copied_to_an_integer_register() {
    let mut nodemap = nodemap(COPY_KINDS_XML);
    let io = MemIo::default();
    nodemap.set_float("FloatToInt", 2.6, &io).expect("write");
    assert_eq!(io.writes(), vec![(0x400, be32(3))]);
}

/// A number switches a boolean on unless it is zero; the target writes its
/// own `<OnValue>` or `<OffValue>`.
#[test]
fn an_integer_is_copied_to_a_boolean() {
    let mut nodemap = nodemap(COPY_KINDS_XML);
    let io = MemIo::default();
    nodemap.set_integer("IntToBool", 9, &io).expect("on");
    nodemap.set_integer("IntToBool", 0, &io).expect("off");
    assert_eq!(io.writes(), vec![(0x200, be32(5)), (0x200, be32(4))]);
}

/// A boolean reaches another as on or off, not as its raw value: this one's
/// `<OffValue>` is not zero. A numeric target gets the raw value.
#[test]
fn a_boolean_is_copied_to_a_boolean_as_its_state() {
    let mut nodemap = nodemap(COPY_KINDS_XML);
    let io = MemIo::default();
    nodemap.set_bool("BoolToBool", true, &io).expect("on");
    nodemap.set_bool("BoolToBool", false, &io).expect("off");
    nodemap.set_bool("BoolToFloat", false, &io).expect("raw");
    assert_eq!(
        io.writes(),
        vec![
            (0x200, be32(5)),
            (0x200, be32(4)),
            (0x100, 2.0f64.to_be_bytes().to_vec()),
        ]
    );
}

/// A number reaches an enumeration as the entry with that value, whatever
/// that entry's name; a number no entry has is refused.
#[test]
fn a_number_is_copied_to_an_enumeration() {
    let mut nodemap = nodemap(COPY_KINDS_XML);
    let io = MemIo::default();
    nodemap.set_integer("IntToEnum", 1, &io).expect("integer");
    nodemap.set_float("FloatToEnum", 7.0, &io).expect("float");
    nodemap.set_enum("EnumToEnum", "Fast", &io).expect("entry");
    assert_eq!(
        io.writes(),
        vec![(0x300, be32(1)), (0x300, be32(7)), (0x300, be32(7))]
    );
    let err = nodemap
        .set_integer("IntToEnum", 3, &io)
        .expect_err("no entry 3");
    assert!(
        matches!(&err, GenApiError::EnumValueUnknown { node, value: 3 } if node == "EnumTarget"),
        "{err}"
    );
}

/// A `<Converter>` target maps the value through its own formula. A converter
/// writes to its `<pValue>` by the same rules: over an `<Enumeration>` it
/// selects the entry its formula gives, over another converter it chains.
#[test]
fn converters_take_and_give_a_number() {
    let mut nodemap = nodemap(COPY_KINDS_XML);
    let io = MemIo::default();
    nodemap.set_integer("IntToConverter", 3, &io).expect("copy");
    nodemap.set_float("OverEnum", 6.0, &io).expect("entry");
    nodemap.set_integer("OverConverter", 3, &io).expect("chain");
    assert_eq!(
        io.writes(),
        vec![(0x400, be32(6)), (0x300, be32(7)), (0x400, be32(8))]
    );
}

/// Copies that lead back to a node being written. No corpus document has
/// one; a write must return an error rather than recurse without end.
const COPY_CYCLES_XML: &str = r#"
<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="A"><Value>0</Value><pValueCopy>B</pValueCopy></Integer>
  <Integer Name="B"><Value>0</Value><pValueCopy>A</pValueCopy></Integer>
  <Integer Name="Self"><Value>0</Value><pValueCopy>Self</pValueCopy></Integer>
  <Float Name="One"><Value>0</Value><pValueCopy>Two</pValueCopy></Float>
  <Integer Name="Two"><Value>0</Value><pValueCopy>Three</pValueCopy></Integer>
  <Boolean Name="Three"><Value>0</Value><pValueCopy>One</pValueCopy></Boolean>
  <Integer Name="Source"><Value>0</Value><pValueCopy>Front</pValueCopy></Integer>
  <Integer Name="Front"><pValue>Source</pValue></Integer>
  <Integer Name="Scaled"><Value>0</Value><pValueCopy>Scale</pValueCopy></Integer>
  <IntConverter Name="Scale"><FormulaTo>FROM</FormulaTo><FormulaFrom>TO</FormulaFrom><pValue>Scaled</pValue></IntConverter>
  <Integer Name="Fork"><Value>0</Value><pValueCopy>Left</pValueCopy><pValueCopy>Right</pValueCopy></Integer>
  <Integer Name="Left"><pValue>Shared</pValue></Integer>
  <Integer Name="Right"><pValue>Shared</pValue></Integer>
  <IntReg Name="Shared"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <Port Name="Device"/>
</RegisterDescription>"#;

fn assert_cycle(result: Result<(), GenApiError>, through: &str) {
    match result {
        Err(GenApiError::ExprEval {
            source: EvalError::Cycle(node),
            ..
        }) => assert_eq!(node, through),
        other => panic!("{through}: expected a cycle, got {other:?}"),
    }
}

/// Two nodes that copy to each other, and one that copies to itself.
#[test]
fn mutual_copies_are_an_error() {
    let mut nodemap = nodemap(COPY_CYCLES_XML);
    let io = MemIo::default();
    assert_cycle(nodemap.set_integer("A", 1, &io), "A");
    assert_cycle(nodemap.set_integer("B", 1, &io), "B");
    assert_cycle(nodemap.set_integer("Self", 1, &io), "Self");
}

/// A cycle of three nodes of three kinds.
#[test]
fn a_longer_copy_cycle_is_an_error() {
    let mut nodemap = nodemap(COPY_CYCLES_XML);
    let io = MemIo::default();
    assert_cycle(nodemap.set_float("One", 1.0, &io), "One");
}

/// The way back is a `<pValue>`: an `<Integer>`'s, or an `<IntConverter>`'s.
#[test]
fn a_copy_cycle_through_p_value_is_an_error() {
    let mut nodemap = nodemap(COPY_CYCLES_XML);
    let io = MemIo::default();
    assert_cycle(nodemap.set_integer("Source", 1, &io), "Source");
    assert_cycle(nodemap.set_integer("Front", 1, &io), "Front");
    assert_cycle(nodemap.set_integer("Scaled", 1, &io), "Scaled");
}

/// Two copies that end at one register are no cycle: it is written twice.
#[test]
fn copies_that_meet_are_not_a_cycle() {
    let mut nodemap = nodemap(COPY_CYCLES_XML);
    let io = MemIo::default();
    nodemap.set_integer("Fork", 1, &io).expect("write");
    assert_eq!(io.writes(), vec![(0x100, be32(1)), (0x100, be32(1))]);
}

/// A write reaches the copies, so what depends on them may change too: the
/// limit here is read from the register the copy of a copy writes.
#[test]
fn invalidated_by_follows_the_copies() {
    let nodemap = nodemap(
        r#"<RegisterDescription SchemaMajorVersion="1" SchemaMinorVersion="1" SchemaSubMinorVersion="0">
  <Integer Name="Source"><pValueCopy>Copy</pValueCopy><pValue>SourceValue</pValue></Integer>
  <Integer Name="SourceValue"><Value>0</Value></Integer>
  <Integer Name="Copy"><pValue>CopyReg</pValue></Integer>
  <IntReg Name="CopyReg"><Address>0x100</Address><Length>4</Length><AccessMode>RW</AccessMode><pPort>Device</pPort></IntReg>
  <Integer Name="Dependent"><Value>0</Value><pMax>CopyReg</pMax></Integer>
  <Integer Name="Unrelated"><Value>0</Value></Integer>
  <Port Name="Device"/>
</RegisterDescription>"#,
    );
    assert_eq!(
        nodemap.invalidated_by("Source"),
        ["Copy", "CopyReg", "Dependent", "SourceValue"]
    );
    assert_eq!(
        nodemap.invalidated_by("Copy"),
        ["CopyReg", "Dependent"],
        "a write of the copy does not reach its source"
    );
}
