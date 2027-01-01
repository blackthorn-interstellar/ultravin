//! The single source of truth for the embedded artifact schema.
//!
//! Struct-of-arrays, all sorted `Vec`s — no `HashMap` ever reaches the archive,
//! so identical input bytes produce a byte-identical archive (stable blake3).
//! Strings live in one shared arena and are referenced by a `u32` offset id.
//!
//! Shared by `ultravin-build` (which constructs and serializes it) and
//! `ultravin::db` (which loads and queries it). One definition, one format.

use rkyv::{Archive, Deserialize, Serialize};

/// Sentinel for a NULL `i32` column (real ids are positive).
pub const NULL_I32: i32 = i32::MIN;
/// Sentinel for a NULL `i64` timestamp column.
pub const NULL_I64: i64 = i64::MIN;

/// Element ids exempt from per-element dedup (kept even when duplicated).
pub const EXEMPT_ELEMENTS: [i32; 8] = [114, 121, 129, 150, 154, 155, 169, 186];

const EXEMPT_BASE: i32 = 114;
const EXEMPT_MASK: u128 = {
    let mut mask = 0u128;
    let mut i = 0;
    while i < EXEMPT_ELEMENTS.len() {
        let shift = (EXEMPT_ELEMENTS[i] - EXEMPT_BASE) as u32;
        assert!(EXEMPT_ELEMENTS[i] >= EXEMPT_BASE && shift < 128);
        mask |= 1u128 << shift;
        i += 1;
    }
    mask
};

/// `true` if `element_id` skips the dedup pass.
#[inline]
pub const fn is_exempt(element_id: i32) -> bool {
    let shift = (element_id as u32).wrapping_sub(EXEMPT_BASE as u32);
    shift < 128 && (EXEMPT_MASK & (1u128 << shift)) != 0
}

/// Passenger car or MPV (vehicle type 2 or 7): the 2-argument form used where the
/// truck-type carve-out is not consulted.
pub(crate) const fn is_car_or_mpv(vt: i32) -> bool {
    matches!(vt, 2 | 7)
}

const ERRORCODE_WEIGHTS: [i32; 15] = [
    0,      // 0
    -5,     // 1
    -100,   // 2
    -100,   // 3
    -200,   // 4
    -300,   // 5
    -10,    // 6
    -10000, // 7
    -1000,  // 8
    0,      // 9
    0,      // 10
    -20,    // 11
    -20,    // 12
    0,      // 13
    -30,    // 14
];

/// `ErrorCode.weight` for best-pass scoring (port of the `vpic.ErrorCode` table,
/// summed by `fErrorValue`). Unlisted ids (0, 9, 10) weigh 0.
#[inline]
pub fn errorcode_weight(id: i32) -> i32 {
    if let Some(&w) = ERRORCODE_WEIGHTS.get(id as usize) {
        w
    } else if id == 400 {
        -40
    } else {
        0
    }
}

/// The output `ORDER BY` rank for a `GroupName` (port of the `spvindecode`
/// `CASE coalesce(e.GroupName, '')`). Unlisted groups rank 99.
pub fn group_rank(group_name: &str) -> i32 {
    match group_name {
        "" => 0,
        "General" => 1,
        "Exterior / Body" => 2,
        "Exterior / Dimension" => 3,
        "Exterior / Truck" => 4,
        "Exterior / Trailer" => 5,
        "Exterior / Wheel tire" => 6,
        "Exterior / Motorcycle" => 7,
        "Exterior / Bus" => 8,
        "Interior" => 9,
        "Interior / Seat" => 10,
        "Mechanical / Transmission" => 11,
        "Mechanical / Drivetrain" => 12,
        "Mechanical / Brake" => 13,
        "Mechanical / Battery" => 14,
        "Mechanical / Battery / Charger" => 15,
        "Engine" => 16,
        "Passive Safety System" => 17,
        "Passive Safety System / Air Bag Location" => 18,
        "Active Safety System" => 19,
        "Active Safety System / Maintaining Safe Distance" => 20,
        "Active Safety System / Forward Collision Prevention" => 21,
        "Active Safety System / Lane and Side Assist" => 22,
        "Active Safety System / Backing Up and Parking" => 23,
        "Active Safety System / 911 Notification" => 24,
        "Active Safety System / Lighting Technologies" => 25,
        "Internal" => 26,
        _ => 99,
    }
}

/// Lookup source tables, in a fixed canonical order; the index is the `tag`.
/// (NCSA views 96/97/98 are W2 — deferred.)
pub const LOOKUP_TABLES: &[&str] = &[
    "batterytype",
    "bedtype",
    "bodycab",
    "bodystyle",
    "destinationmarket",
    "drivetype",
    "entertainmentsystem",
    "fueltype",
    "grossvehicleweightrating",
    "make",
    "manufacturer",
    "model",
    "steering",
    "transmission",
    "vehicletype",
    "brakesystem",
    "airbaglocations",
    "wheelbasetype",
    "valvetraindesign",
    "engineconfiguration",
    "airbaglocfront",
    "fueldeliverytype",
    "airbaglocknee",
    "evdriveunit",
    "country",
    "pretensioner",
    "seatbeltsall",
    "adaptivecruisecontrol",
    "abs",
    "autobrake",
    "blindspotmonitoring",
    "ecs",
    "tractioncontrol",
    "forwardcollisionwarning",
    "lanedeparturewarning",
    "lanekeepsystem",
    "rearvisibilitycamera",
    "parkassist",
    "trailertype",
    "trailerbodytype",
    "coolingtype",
    "electrificationlevel",
    "chargerlevel",
    "turbo",
    "errorcode",
    "axleconfiguration",
    "busfloorconfigtype",
    "bustype",
    "custommotorcycletype",
    "motorcyclesuspensiontype",
    "motorcyclechassistype",
    "tpms",
    "dynamicbrakesupport",
    "pedestrianautomaticemergencybraking",
    "autoreversesystem",
    "automaticpedestrainalertingsound",
    "can_aacn",
    "edr",
    "keylessignition",
    "daytimerunninglight",
    "lowerbeamheadlamplightsource",
    "semiautomaticheadlampbeamswitching",
    "adaptivedrivingbeam",
    "rearcrosstrafficalert",
    "rearautomaticemergencybraking",
    "blindspotintervention",
    "lanecenteringassistance",
    "nonlanduse",
    "fueltanktype",
    "fueltankmaterial",
    "combinedbrakingsystem",
    "wheeliemitigation",
    // Not an element lookup: `id` is the model year, `name` the VIN descriptor.
    VIN_DESCRIPTOR,
];

/// Element id -> lookup table name pairs (port of the `CASE ElementId` in
/// `felementattributevalue`). NCSA views (96/97/98) are omitted (W2 — resolve
/// to raw id).
const ELEMENT_LOOKUP_MAP: &[(i32, &str)] = &[
    (2, "batterytype"),
    (3, "bedtype"),
    (4, "bodycab"),
    (5, "bodystyle"),
    (10, "destinationmarket"),
    (15, "drivetype"),
    (23, "entertainmentsystem"),
    (24, "fueltype"),
    (66, "fueltype"),
    (25, "grossvehicleweightrating"),
    (184, "grossvehicleweightrating"),
    (185, "grossvehicleweightrating"),
    (190, "grossvehicleweightrating"),
    (26, "make"),
    (27, "manufacturer"),
    (28, "model"),
    (36, "steering"),
    (37, "transmission"),
    (39, "vehicletype"),
    (42, "brakesystem"),
    (55, "airbaglocations"),
    (56, "airbaglocations"),
    (107, "airbaglocations"),
    (60, "wheelbasetype"),
    (62, "valvetraindesign"),
    (64, "engineconfiguration"),
    (65, "airbaglocfront"),
    (67, "fueldeliverytype"),
    (69, "airbaglocknee"),
    (72, "evdriveunit"),
    (75, "country"),
    (78, "pretensioner"),
    (79, "seatbeltsall"),
    (81, "adaptivecruisecontrol"),
    (86, "abs"),
    (87, "autobrake"),
    (88, "blindspotmonitoring"),
    (99, "ecs"),
    (100, "tractioncontrol"),
    (101, "forwardcollisionwarning"),
    (102, "lanedeparturewarning"),
    (103, "lanekeepsystem"),
    (104, "rearvisibilitycamera"),
    (105, "parkassist"),
    (116, "trailertype"),
    (117, "trailerbodytype"),
    (122, "coolingtype"),
    (126, "electrificationlevel"),
    (127, "chargerlevel"),
    (135, "turbo"),
    (143, "errorcode"),
    (145, "axleconfiguration"),
    (148, "busfloorconfigtype"),
    (149, "bustype"),
    (151, "custommotorcycletype"),
    (152, "motorcyclesuspensiontype"),
    (153, "motorcyclechassistype"),
    (168, "tpms"),
    (170, "dynamicbrakesupport"),
    (171, "pedestrianautomaticemergencybraking"),
    (172, "autoreversesystem"),
    (173, "automaticpedestrainalertingsound"),
    (174, "can_aacn"),
    (175, "edr"),
    (176, "keylessignition"),
    (177, "daytimerunninglight"),
    (178, "lowerbeamheadlamplightsource"),
    (179, "semiautomaticheadlampbeamswitching"),
    (180, "adaptivedrivingbeam"),
    (183, "rearcrosstrafficalert"),
    (192, "rearautomaticemergencybraking"),
    (193, "blindspotintervention"),
    (194, "lanecenteringassistance"),
    (195, "nonlanduse"),
    (200, "fueltanktype"),
    (201, "fueltankmaterial"),
    (202, "combinedbrakingsystem"),
    (203, "wheeliemitigation"),
];

const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn const_tag_of_table(name: &str) -> u8 {
    let mut i = 0;
    while i < LOOKUP_TABLES.len() {
        if bytes_eq(LOOKUP_TABLES[i].as_bytes(), name.as_bytes()) {
            return i as u8;
        }
        i += 1;
    }
    0xFF
}

const ELEMENT_LOOKUP_TAGS: [u8; 256] = {
    assert!(LOOKUP_TABLES.len() < 255);
    let mut tags = [0xFFu8; 256];
    let mut i = 0;
    while i < ELEMENT_LOOKUP_MAP.len() {
        let (id, name) = ELEMENT_LOOKUP_MAP[i];
        assert!(id >= 0 && id < 256);
        let tag = const_tag_of_table(name);
        assert!(tag != 0xFF);
        assert!(tags[id as usize] == 0xFF);
        tags[id as usize] = tag;
        i += 1;
    }
    tags
};

/// The lookup source table backing a given element id (port of the
/// `CASE ElementId` in `felementattributevalue`). NCSA views (96/97/98)
/// return `None` (W2 — resolve to raw id).
pub fn lookup_table_for_element(element_id: i32) -> Option<&'static str> {
    element_lookup_tag(element_id).map(|tag| LOOKUP_TABLES[usize::from(tag)])
}

/// `vpic.VinDescriptor`: VIN prefixes NHTSA pins to one model year.
pub const VIN_DESCRIPTOR: &str = "vindescriptor";

/// The `tag` for a lookup table name, or `None` if it is not a lookup source.
pub fn tag_of_table(name: &str) -> Option<u16> {
    LOOKUP_TABLES
        .iter()
        .position(|t| *t == name)
        .map(|i| i as u16)
}

/// The `tag` (index into `lookups`) for an element id.
#[inline]
pub const fn element_lookup_tag(element_id: i32) -> Option<u16> {
    if element_id >= 0 && (element_id as usize) < ELEMENT_LOOKUP_TAGS.len() {
        let tag = ELEMENT_LOOKUP_TAGS[element_id as usize];
        if tag != 0xFF {
            return Some(tag as u16);
        }
    }
    None
}

#[cfg(test)]
mod lookup_tag_tests {
    use super::*;

    #[test]
    fn element_lookup_tag_matches_map_and_bounds() {
        assert!(LOOKUP_TABLES.len() < 255);
        for &(id, name) in ELEMENT_LOOKUP_MAP {
            assert_eq!(element_lookup_tag(id), tag_of_table(name), "id {id}");
            assert_eq!(lookup_table_for_element(id), Some(name), "id {id}");
        }
        for id in [i32::MIN, -1, 0, 1, 96, 97, 98, 255, 256, 512, i32::MAX] {
            let expected = ELEMENT_LOOKUP_MAP
                .iter()
                .find(|&&(k, _)| k == id)
                .and_then(|&(_, name)| tag_of_table(name));
            assert_eq!(element_lookup_tag(id), expected, "id {id}");
            assert_eq!(
                lookup_table_for_element(id),
                expected.map(|t| LOOKUP_TABLES[usize::from(t)]),
                "id {id}"
            );
        }
        for id in 0..=512 {
            let expected = ELEMENT_LOOKUP_MAP
                .iter()
                .find(|&&(k, _)| k == id)
                .and_then(|&(_, name)| tag_of_table(name));
            assert_eq!(element_lookup_tag(id), expected, "id {id}");
        }
    }
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct Wmi {
    pub id: i32,
    pub wmi: u32,
    pub manufacturerid: i32,
    pub makeid: i32,
    pub vehicletypeid: i32,
    pub trucktypeid: i32,
    pub publicavailabilitydate: i64,
    pub createdon_key: i64,
}

impl ArchivedWmi {
    /// Passenger car / MPV / light truck: the flag `fVINCheckDigit2`, model-year
    /// resolution and the error scan all gate on (vehicle type 2 or 7, or a
    /// vehicle-type-3 truck whose truck type is 1).
    pub(crate) fn is_car_mpv_lt(&self) -> bool {
        let vt = self.vehicletypeid.to_native();
        matches!(vt, 2 | 7) || (vt == 3 && self.trucktypeid.to_native() == 1)
    }

    /// Is this WMI row published as of `now_micros`? A NULL date means never.
    ///
    /// One definition because two callers must agree on it: decode resolves a VIN
    /// through `Db::wmi_by_str`, which skips rows failing this test, so anything
    /// generating VINs from the raw `wmi` slice hands out VINs the decoder reports
    /// as error 7, "manufacturer not registered".
    pub(crate) fn is_public(&self, now_micros: i64) -> bool {
        let pad = self.publicavailabilitydate.to_native();
        pad != NULL_I64 && pad <= now_micros
    }
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct WmiVinSchema {
    pub id: i32,
    pub wmiid: i32,
    pub vinschemaid: i32,
    pub yearfrom: i32,
    pub yearto: i32,
}

impl ArchivedWmiVinSchema {
    /// `yearto`, or `sentinel` when the column is NULL (the band has no upper
    /// bound). The decode path passes 2999, the generation path 9999; both exceed
    /// every real model year, so the comparisons behave identically under either.
    pub(crate) fn yearto_or(&self, sentinel: i32) -> i32 {
        let to = self.yearto.to_native();
        if to == NULL_I32 {
            sentinel
        } else {
            to
        }
    }
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct VinSchema {
    pub id: i32,
    pub tobeqced: bool,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct Pattern {
    pub id: i32,
    pub vinschemaid: i32,
    pub keys: u32,
    pub keys_regex: u32,
    pub elementid: i32,
    pub attributeid: u32,
    pub createdon_key: i64,
    pub specificity: u8,
    pub has_bracket: bool,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct Element {
    pub id: i32,
    pub name: u32,
    pub code: u32,
    pub isprivate: bool,
    pub groupname: u32,
    pub datatype: u32,
    pub decode: u32,
    pub decode_present: bool,
    /// `Element.weight` for best-pass scoring (`NULL_I32` when null).
    pub weight: i32,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct MakeModel {
    pub makeid: i32,
    pub modelid: i32,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct WmiMake {
    pub wmiid: i32,
    pub makeid: i32,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct EngineModel {
    pub id: i32,
    pub name: u32,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct EngineModelPattern {
    pub id: i32,
    pub enginemodelid: i32,
    pub elementid: i32,
    pub attributeid: u32,
    pub createdon_key: i64,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct DefaultValue {
    pub id: i32,
    pub elementid: i32,
    pub vehicletypeid: i32,
    pub defaultvalue: u32,
    pub defaultvalue_present: bool,
    pub createdon_key: i64,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct VinException {
    pub vin: u32,
    pub checkdigit: bool,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct Conversion {
    pub id: i32,
    pub fromelementid: i32,
    pub toelementid: i32,
    pub formula: u32,
}

#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct LookupRow {
    pub tag: u16,
    pub id: i32,
    pub name: u32,
}

/// `vpic.VehicleSpecSchema` (id, makeid, vehicletypeid, tobeqced).
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct VSpecSchema {
    pub id: i32,
    pub makeid: i32,
    pub vehicletypeid: i32, // NULL_I32 = none
    pub tobeqced: bool,
}

/// `vpic.VSpecSchemaPattern` (id, schemaid).
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct VSpecSchemaPattern {
    pub id: i32,
    pub schemaid: i32,
}

/// `vpic.VehicleSpecPattern` (id, vspecschemapatternid, iskey, elementid,
/// attributeid, changedon=coalesce(updatedon,createdon)).
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct VSpecPattern {
    pub id: i32,
    pub vspecschemapatternid: i32,
    pub iskey: bool,
    pub elementid: i32,
    pub attributeid: u32,
    pub changedon_key: i64,
}

/// `vpic.VehicleSpecSchema_Model` (vehiclespecschemaid, modelid).
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct VSpecSchemaModel {
    pub schemaid: i32,
    pub modelid: i32,
}

/// `vpic.VehicleSpecSchema_Year` (vehiclespecschemaid, year).
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct VSpecSchemaYear {
    pub schemaid: i32,
    pub year: i32,
}

/// The root archive. Every `Vec` is totally ordered (see field comments) so the
/// serialized bytes are a pure function of the dump.
#[derive(Archive, Serialize, Deserialize, Debug, Clone)]
pub struct VpicData {
    /// Shared string arena: `str(id) = bytes[offsets[id]..offsets[id+1]]`.
    pub arena_bytes: Vec<u8>,
    pub arena_offsets: Vec<u32>,
    /// SORTED by (wmi string ASC, id ASC).
    pub wmi: Vec<Wmi>,
    /// SORTED by (wmiid ASC, id ASC).
    pub wmi_vinschema: Vec<WmiVinSchema>,
    /// SORTED by id ASC.
    pub vinschema: Vec<VinSchema>,
    /// SORTED by (vinschemaid ASC, id ASC).
    pub pattern: Vec<Pattern>,
    /// SORTED by id ASC.
    pub element: Vec<Element>,
    /// SORTED by (modelid ASC, makeid ASC).
    pub make_model: Vec<MakeModel>,
    /// SORTED by (wmiid ASC, makeid ASC).
    pub wmi_make: Vec<WmiMake>,
    /// SORTED by id ASC.
    pub enginemodel: Vec<EngineModel>,
    /// SORTED by (enginemodelid ASC, id ASC).
    pub enginemodelpattern: Vec<EngineModelPattern>,
    /// SORTED by (vehicletypeid ASC, id ASC).
    pub defaultvalue: Vec<DefaultValue>,
    /// SORTED by vin string ASC.
    pub vinexception: Vec<VinException>,
    /// SORTED by id ASC.
    pub conversion: Vec<Conversion>,
    /// SORTED by (tag ASC, id ASC).
    pub lookups: Vec<LookupRow>,
    /// The smallest VIN set exercising every decode behaviour this data can
    /// reach, computed by `ultravin-build` (see `crate::cover`). Two or three
    /// kilobytes, so the artifact carries it rather than making callers compute
    /// half a million decodes.
    pub cover: Vec<String>,
    /// SORTED by (makeid ASC, id ASC).
    pub vspecschema: Vec<VSpecSchema>,
    /// SORTED by (schemaid ASC, id ASC).
    pub vspecschemapattern: Vec<VSpecSchemaPattern>,
    /// SORTED by (vspecschemapatternid ASC, id ASC).
    pub vspecpattern: Vec<VSpecPattern>,
    /// SORTED by (schemaid ASC, modelid ASC).
    pub vspecschemamodel: Vec<VSpecSchemaModel>,
    /// SORTED by (schemaid ASC, year ASC).
    pub vspecschemayear: Vec<VSpecSchemaYear>,
}

/// Artifact magic bytes.
pub const MAGIC: [u8; 8] = *b"ULTRAVIN";
/// On-disk format version.
pub const FORMAT_VERSION: u16 = 1;
/// Fixed header length prepended to the rkyv buffer.
pub const HEADER_LEN: usize = 64;

/// Validate magic + format on the *full* artifact bytes (header + body).
pub fn check_header(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < HEADER_LEN {
        return Err("artifact too small".into());
    }
    if bytes[..8] != MAGIC {
        return Err("bad artifact magic".into());
    }
    let fmt = u16::from_le_bytes([bytes[8], bytes[9]]);
    if fmt != FORMAT_VERSION {
        return Err(format!("artifact format {fmt} != {FORMAT_VERSION}"));
    }
    Ok(())
}

/// Fully validate an **untrusted** rkyv body (the artifact minus its header;
/// must be 16-byte aligned) and return the archived root.
///
/// Three proofs, in order: checked `rkyv::access` (layout + alignment),
/// `validate_arena` (every interned string is UTF-8 — the decode hot path
/// reads them with `from_utf8_unchecked`), and `check_element_ids` (bounds the
/// dense element index a crafted id could blow up). This is the one gate for
/// bytes that did not come out of our own importer in this same build: the
/// `Db::from_bytes`/`Db::open` loaders and the build script's `ULTRAVIN_DATA`
/// bake-in all go through it.
pub fn validate_body(body: &[u8]) -> Result<&ArchivedVpicData, String> {
    let archived = rkyv::access::<ArchivedVpicData, rkyv::rancor::Error>(body)
        .map_err(|e| format!("artifact validation failed: {e}"))?;
    validate_arena(archived)?;
    check_element_ids(archived)?;
    check_string_ids(archived)?;
    check_order(archived)?;
    Ok(archived)
}

/// Every `u32` string reference must name an arena string: `Db::s` indexes the
/// offsets directly, and the lazy caches walk whole tables, so one bad id in an
/// unused row would panic every decode.
fn check_string_ids(a: &ArchivedVpicData) -> Result<(), String> {
    let count = a.arena_offsets.len() - 1; // non-empty: `validate_arena`
    let check = |table: &str, ids: &mut dyn Iterator<Item = u32>| {
        for id in ids {
            if id as usize >= count {
                return Err(format!("{table} string id {id} out of range"));
            }
        }
        Ok(())
    };
    check("wmi", &mut a.wmi.iter().map(|r| r.wmi.to_native()))?;
    check(
        "pattern",
        &mut a
            .pattern
            .iter()
            .flat_map(|r| [r.keys, r.keys_regex, r.attributeid].map(|id| id.to_native())),
    )?;
    check(
        "element",
        &mut a.element.iter().flat_map(|r| {
            [r.name, r.code, r.groupname, r.datatype, r.decode].map(|id| id.to_native())
        }),
    )?;
    check(
        "enginemodel",
        &mut a.enginemodel.iter().map(|r| r.name.to_native()),
    )?;
    check(
        "enginemodelpattern",
        &mut a
            .enginemodelpattern
            .iter()
            .map(|r| r.attributeid.to_native()),
    )?;
    check(
        "defaultvalue",
        &mut a.defaultvalue.iter().map(|r| r.defaultvalue.to_native()),
    )?;
    check(
        "vinexception",
        &mut a.vinexception.iter().map(|r| r.vin.to_native()),
    )?;
    check(
        "conversion",
        &mut a.conversion.iter().map(|r| r.formula.to_native()),
    )?;
    check("lookups", &mut a.lookups.iter().map(|r| r.name.to_native()))?;
    check(
        "vspecpattern",
        &mut a.vspecpattern.iter().map(|r| r.attributeid.to_native()),
    )
}

/// The documented sort orders are load-bearing: range searches and the dense
/// indexes derive spans from the first and last row. Also rejects duplicate
/// vehicle-spec schema ids, which the importer never emits and which would
/// otherwise make the spec join cache quadratic.
fn check_order(a: &ArchivedVpicData) -> Result<(), String> {
    fn sorted<T, K: Ord>(table: &str, rows: &[T], key: impl Fn(&T) -> K) -> Result<(), String> {
        match rows.windows(2).position(|w| key(&w[0]) > key(&w[1])) {
            Some(i) => Err(format!("{table} row {} is out of order", i + 1)),
            None => Ok(()),
        }
    }
    let s = |id: rkyv::rend::u32_le| {
        let i = id.to_native() as usize;
        let range =
            a.arena_offsets[i].to_native() as usize..a.arena_offsets[i + 1].to_native() as usize;
        &a.arena_bytes[range]
    };
    let n = |x: rkyv::rend::i32_le| x.to_native();
    sorted("wmi", &a.wmi, |r| (s(r.wmi), n(r.id)))?;
    sorted("wmi_vinschema", &a.wmi_vinschema, |r| (n(r.wmiid), n(r.id)))?;
    sorted("vinschema", &a.vinschema, |r| n(r.id))?;
    sorted("pattern", &a.pattern, |r| (n(r.vinschemaid), n(r.id)))?;
    sorted("element", &a.element, |r| n(r.id))?;
    sorted("make_model", &a.make_model, |r| (n(r.modelid), n(r.makeid)))?;
    sorted("wmi_make", &a.wmi_make, |r| (n(r.wmiid), n(r.makeid)))?;
    sorted("enginemodel", &a.enginemodel, |r| n(r.id))?;
    sorted("enginemodelpattern", &a.enginemodelpattern, |r| {
        (n(r.enginemodelid), n(r.id))
    })?;
    sorted("defaultvalue", &a.defaultvalue, |r| {
        (n(r.vehicletypeid), n(r.id))
    })?;
    sorted("vinexception", &a.vinexception, |r| s(r.vin))?;
    sorted("conversion", &a.conversion, |r| n(r.id))?;
    sorted("lookups", &a.lookups, |r| (r.tag.to_native(), n(r.id)))?;
    sorted("vspecschema", &a.vspecschema, |r| (n(r.makeid), n(r.id)))?;
    sorted("vspecschemapattern", &a.vspecschemapattern, |r| {
        (n(r.schemaid), n(r.id))
    })?;
    sorted("vspecpattern", &a.vspecpattern, |r| {
        (n(r.vspecschemapatternid), n(r.id))
    })?;
    sorted("vspecschemamodel", &a.vspecschemamodel, |r| {
        (n(r.schemaid), n(r.modelid))
    })?;
    sorted("vspecschemayear", &a.vspecschemayear, |r| {
        (n(r.schemaid), n(r.year))
    })?;
    let mut schema_ids: Vec<i32> = a.vspecschema.iter().map(|r| n(r.id)).collect();
    schema_ids.sort_unstable();
    match schema_ids.windows(2).find(|w| w[0] == w[1]) {
        Some(w) => Err(format!("duplicate vspecschema id {}", w[0])),
        None => Ok(()),
    }
}

/// Prove every arena slice is in range and valid UTF-8.
fn validate_arena(a: &ArchivedVpicData) -> Result<(), String> {
    let bytes = a.arena_bytes.as_slice();
    let offsets = a.arena_offsets.as_slice();
    if offsets.is_empty() {
        return Err("arena offsets empty".into());
    }
    let mut prev = 0usize;
    for (i, off) in offsets.iter().enumerate() {
        let cur = off.to_native() as usize;
        if cur > bytes.len() || cur < prev {
            return Err(format!("arena offset {i} out of range"));
        }
        if i > 0 {
            std::str::from_utf8(&bytes[prev..cur])
                .map_err(|_| format!("arena string {} is not valid UTF-8", i - 1))?;
        }
        prev = cur;
    }
    Ok(())
}

/// The lazily-built `element_index` (`Db::element_index`) is a dense
/// `vec![-1i32; max_element_id + 1]`. On trusted data the real vPIC `Element.id`
/// maximum is ~203, so that vec is a few hundred entries. An untrusted artifact
/// carrying a crafted `Element.id` near `i32::MAX` would instead force a multi-GB
/// allocation (OOM) on the first `element_by_id`. Reject any untrusted artifact
/// whose largest element id exceeds this cap.
///
/// 100_000 is ~500x the real max — far beyond any plausible vPIC growth — while
/// still bounding the dense index to <400 KB (4 bytes/entry). The trusted embedded
/// blob skips this check (see `Db::build_trusted`), so tightening the cap can only
/// reject a hostile external artifact, never the baked-in data.
pub const MAX_ELEMENT_ID: i32 = 100_000;

/// Reject an untrusted artifact whose largest `Element.id` exceeds
/// [`MAX_ELEMENT_ID`] (bounds the dense `element_index` allocation).
fn check_element_ids(a: &ArchivedVpicData) -> Result<(), String> {
    let max = a
        .element
        .iter()
        .map(|e| e.id.to_native())
        .max()
        .unwrap_or(-1);
    if max > MAX_ELEMENT_ID {
        return Err(format!(
            "element id {max} exceeds cap {MAX_ELEMENT_ID} (artifact rejected)"
        ));
    }
    let max_default = a
        .defaultvalue
        .iter()
        .map(|d| d.elementid.to_native())
        .max()
        .unwrap_or(-1);
    if max_default > MAX_ELEMENT_ID {
        return Err(format!(
            "defaultvalue element id {max_default} exceeds cap {MAX_ELEMENT_ID} (artifact rejected)"
        ));
    }
    Ok(())
}

/// Serialize `data` into a self-describing artifact: a 64-byte header
/// (magic, format/builder version, blake3, root offset) followed by the rkyv
/// buffer. Deterministic: identical `data` + `builder_version` => identical bytes.
pub fn serialize_artifact(data: &VpicData, builder_version: u32) -> Vec<u8> {
    let body = rkyv::to_bytes::<rkyv::rancor::Error>(data).expect("rkyv serialize");
    let mut hasher = blake3::Hasher::new();
    hasher.update(&body);
    hasher.update(&builder_version.to_le_bytes());
    let hash = hasher.finalize();
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&builder_version.to_le_bytes());
    out.extend_from_slice(hash.as_bytes()); // 32 bytes -> ends at 46
    out.extend_from_slice(&(HEADER_LEN as u64).to_le_bytes()); // root offset -> ends at 54
    out.resize(HEADER_LEN, 0);
    out.extend_from_slice(&body);
    out
}

/// The blake3 digest recorded in an artifact header, as lowercase hex.
///
/// Empty for anything too short to hold a header, matching the builder's twin
/// (`build.rs::artifact_blake3`) rather than panicking on a truncated file.
pub fn artifact_blake3_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    if bytes.len() < HEADER_LEN {
        return String::new();
    }
    let mut s = String::with_capacity(64);
    for b in &bytes[14..46] {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Compute the artifact digest from its body and builder version.
pub fn compute_artifact_blake3_hex(bytes: &[u8]) -> String {
    if bytes.len() < HEADER_LEN {
        return String::new();
    }
    let mut h = blake3::Hasher::new();
    h.update(&bytes[HEADER_LEN..]);
    h.update(&bytes[10..14]);
    h.finalize().to_hex().to_string()
}

impl VpicData {
    /// Resolve an arena string id to its `&str`.
    pub fn s(&self, id: u32) -> &str {
        let i = id as usize;
        let start = self.arena_offsets[i] as usize;
        let end = self.arena_offsets[i + 1] as usize;
        // Arena bytes are valid UTF-8 by construction (interned from &str).
        std::str::from_utf8(&self.arena_bytes[start..end]).unwrap_or("")
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;

    fn empty() -> VpicData {
        VpicData {
            cover: Vec::new(),
            arena_bytes: vec![0],
            arena_offsets: vec![0, 0],
            wmi: Vec::new(),
            wmi_vinschema: Vec::new(),
            vinschema: Vec::new(),
            pattern: Vec::new(),
            element: Vec::new(),
            make_model: Vec::new(),
            wmi_make: Vec::new(),
            enginemodel: Vec::new(),
            enginemodelpattern: Vec::new(),
            defaultvalue: Vec::new(),
            vinexception: Vec::new(),
            conversion: Vec::new(),
            lookups: Vec::new(),
            vspecschema: Vec::new(),
            vspecschemapattern: Vec::new(),
            vspecpattern: Vec::new(),
            vspecschemamodel: Vec::new(),
            vspecschemayear: Vec::new(),
        }
    }

    fn validate(data: &VpicData) -> Result<(), String> {
        let bytes = serialize_artifact(data, 0);
        let mut body = rkyv::util::AlignedVec::<16>::new();
        body.extend_from_slice(&bytes[HEADER_LEN..]);
        validate_body(&body).map(|_| ())
    }

    #[test]
    fn validation_rejects_dangling_string_ids() {
        assert_eq!(validate(&empty()), Ok(()));
        let mut data = empty();
        data.vinexception.push(VinException {
            vin: 1,
            checkdigit: true,
        });
        assert_eq!(
            validate(&data),
            Err("vinexception string id 1 out of range".into())
        );
        let mut data = empty();
        data.element.push(Element {
            id: 1,
            name: 0,
            code: 0,
            isprivate: false,
            groupname: 0,
            datatype: 0,
            decode: 2,
            decode_present: true,
            weight: NULL_I32,
        });
        assert_eq!(
            validate(&data),
            Err("element string id 2 out of range".into())
        );
    }

    #[test]
    fn validation_rejects_unsorted_rows_and_duplicate_spec_schemas() {
        let mut data = empty();
        data.lookups = [0, 100, 1]
            .map(|id| LookupRow {
                tag: 0,
                id,
                name: 0,
            })
            .into();
        assert_eq!(validate(&data), Err("lookups row 2 is out of order".into()));
        let mut data = empty();
        data.vspecschema = [1, 2]
            .map(|makeid| VSpecSchema {
                id: 7,
                makeid,
                vehicletypeid: NULL_I32,
                tobeqced: false,
            })
            .into();
        assert_eq!(validate(&data), Err("duplicate vspecschema id 7".into()));
    }

    #[test]
    fn computed_digest_does_not_trust_a_stale_header() {
        let data = empty();
        let mut bytes = serialize_artifact(&data, 0);
        assert_eq!(
            artifact_blake3_hex(&bytes),
            compute_artifact_blake3_hex(&bytes)
        );
        *bytes.last_mut().expect("serialized body") ^= 1;
        assert_ne!(
            artifact_blake3_hex(&bytes),
            compute_artifact_blake3_hex(&bytes)
        );
    }

    #[test]
    fn is_exempt_bitmask_matches_exempt_elements() {
        for id in [i32::MIN, i32::MIN + 114, -1000, -1]
            .into_iter()
            .chain(0..=512)
            .chain([i32::MAX - 1, i32::MAX])
        {
            assert_eq!(
                is_exempt(id),
                EXEMPT_ELEMENTS.contains(&id),
                "mismatch for element id {id}"
            );
        }
    }
}
