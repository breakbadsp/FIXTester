//! What the tags of one session mean: the standard dictionary of its FIX version, or a complete
//! dictionary that the user loads from a QuickFIX XML file.
//!
//! A venue can use a standard tag for another purpose. So a loaded dictionary replaces the
//! standard one. It does not extend it. The session layer (Logon, sequence numbers, resends)
//! always uses the standard tags and messages.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Mutex, PoisonError};

use fix_codec::{Decoder, GroupDef, Member, tag};
use fix_dict::{
    VenueDictionary, Version,
    schema::{Dictionary, EnumValue, FieldDef, FieldType, MessageDef, Section},
};
use fixreagent::{Member as Source, Profile as Rules};

use crate::model::FIELDS_MAX;
use crate::{Result, invalid};

/// The largest dictionary file.
pub const XML_MAX: usize = 4 * 1024 * 1024;
const NAME_MAX: usize = 120;

/// The order fields that a dictionary must have. The others can be absent.
const ORDER_FIELDS_NEEDED: [u32; 4] = [11, 38, 54, 55];
/// The messages that the order forms, the blotter, the reply actions, the load tests and the OMS
/// suite write or read. Their standard bodies give the fields that must keep their meaning.
const ORDER_MESSAGES: [(&str, &str); 13] = [
    ("8", "ExecutionReport"),
    ("9", "OrderCancelReject"),
    ("AB", "NewOrderMultileg"),
    ("AC", "MultilegOrderCancelReplace"),
    ("D", "NewOrderSingle"),
    ("E", "NewOrderList"),
    ("F", "OrderCancelRequest"),
    ("G", "OrderCancelReplaceRequest"),
    ("H", "OrderStatusRequest"),
    ("Q", "DontKnowTrade"),
    ("j", "BusinessMessageReject"),
    ("q", "OrderMassCancelRequest"),
    ("r", "OrderMassCancelReport"),
];

/// The header and trailer fields that the session layer writes in each message.
const SESSION_FIELDS: [(u32, &str); 8] = [
    (8, "BeginString"),
    (9, "BodyLength"),
    (10, "CheckSum"),
    (34, "MsgSeqNum"),
    (35, "MsgType"),
    (49, "SenderCompID"),
    (52, "SendingTime"),
    (56, "TargetCompID"),
];
/// The messages that the session layer sends and reads.
const SESSION_MESSAGES: [(&str, &str); 7] = [
    ("0", "Heartbeat"),
    ("1", "TestRequest"),
    ("2", "ResendRequest"),
    ("3", "Reject"),
    ("4", "SequenceReset"),
    ("5", "Logout"),
    ("A", "Logon"),
];
/// The flags that the session layer reads in each message. It rejects another value.
const SESSION_FLAGS: [u32; 4] = [
    tag::POSS_DUP_FLAG,
    tag::POSS_RESEND,
    tag::GAP_FILL_FLAG,
    tag::RESET_SEQ_NUM_FLAG,
];

/// A loaded dictionary. It is leaked, because the tables borrow their groups from themselves.
struct Custom {
    dictionary: &'static Dictionary,
    validator: VenueDictionary,
    rules: Rules,
    xml: String,
    standard_orders: bool,
}

/// The dictionary that a session profile holds.
#[derive(Clone)]
pub struct SessionDictionary {
    name: String,
    custom: &'static Custom,
}

impl fmt::Debug for SessionDictionary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionDictionary")
            .field("name", &self.name)
            .field("digest", &self.digest())
            .finish_non_exhaustive()
    }
}

/// The loaded dictionaries by digest. A dictionary is loaded and leaked once for each process,
/// however many sessions use it.
static LOADED: Mutex<BTreeMap<String, &'static Custom>> = Mutex::new(BTreeMap::new());

fn loaded(digest: &str) -> Option<&'static Custom> {
    let known = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    known.get(digest).copied()
}

impl SessionDictionary {
    /// Reads a complete QuickFIX XML dictionary. `name` is a label, usually the file name.
    pub fn load(version: Version, name: &str, xml: &str) -> Result<Self> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > NAME_MAX || name.contains(char::is_control) {
            return Err(invalid(format!(
                "Give the dictionary a name with 1 to {NAME_MAX} characters."
            )));
        }
        let custom =
            load_custom(version, xml).map_err(|error| invalid(format!("Dictionary: {error}")))?;
        Ok(Self {
            name: name.to_owned(),
            custom,
        })
    }

    /// Reads a dictionary file.
    pub fn read(version: Version, path: &str) -> Result<Self> {
        let (name, xml) = read_file(path)?;
        Self::load(version, &name, &xml)
    }

    /// The dictionary of a saved session. It reads `xml` only when no session of this process
    /// has loaded the dictionary.
    pub(crate) fn stored(
        version: Version,
        name: String,
        digest: String,
        xml: impl FnOnce() -> Result<String>,
    ) -> Result<Self> {
        let custom = if let Some(custom) = loaded(&digest) {
            custom
        } else {
            let custom = load_custom(version, &xml()?)
                .map_err(|error| invalid(format!("Saved dictionary {name}: {error}")))?;
            // A later release can compute another digest. Keep the saved one as a second key.
            let mut known = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
            known.insert(digest, custom);
            custom
        };
        Ok(Self { name, custom })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> Version {
        self.custom.validator.version()
    }

    pub(crate) fn digest(&self) -> &str {
        self.custom.rules.digest()
    }

    pub(crate) fn xml(&self) -> &str {
        &self.custom.xml
    }

    pub fn dialect(&self) -> Dialect {
        Dialect {
            version: self.version(),
            custom: Some(self.custom),
        }
    }
}

/// The name and the text of a dictionary file.
pub(crate) fn read_file(path: &str) -> Result<(String, String)> {
    let path = std::path::Path::new(path.trim());
    let fail = |error: String| invalid(format!("Dictionary {}: {error}", path.display()));
    let size = std::fs::metadata(path)
        .map_err(|error| fail(error.to_string()))?
        .len();
    if size > XML_MAX as u64 {
        return Err(fail("the file is larger than 4 MiB".into()));
    }
    let bytes = std::fs::read(path).map_err(|error| fail(error.to_string()))?;
    let xml = String::from_utf8(bytes).map_err(|_| fail("save the file as UTF-8".into()))?;
    let name = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    Ok((name, xml))
}

/// The FIX version of a session and the dictionary that gives its tags their meaning.
#[derive(Clone, Copy)]
pub struct Dialect {
    version: Version,
    custom: Option<&'static Custom>,
}

impl fmt::Debug for Dialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dialect")
            .field("version", &self.version)
            .field("custom", &self.custom.map(|custom| custom.rules.digest()))
            .finish()
    }
}

impl From<Version> for Dialect {
    fn from(version: Version) -> Self {
        Self {
            version,
            custom: None,
        }
    }
}

impl Dialect {
    pub fn version(self) -> Version {
        self.version
    }

    pub fn begin_string(self) -> &'static str {
        self.version.begin_string()
    }

    pub fn dictionary(self) -> &'static Dictionary {
        self.custom
            .map_or_else(|| self.version.dictionary(), |custom| custom.dictionary)
    }

    pub fn is_custom(self) -> bool {
        self.custom.is_some()
    }

    pub(crate) fn validator(self) -> Cow<'static, VenueDictionary> {
        self.custom.map_or_else(
            || Cow::Owned(VenueDictionary::standard(self.version)),
            |custom| Cow::Borrowed(&custom.validator),
        )
    }

    /// The length tags and the data tags that follow them.
    pub fn data_fields(self) -> &'static [(u32, u32)] {
        self.custom
            .map_or(&tag::DATA_FIELDS[..], |custom| custom.dictionary.data_pairs)
    }

    pub fn decoder(self) -> Decoder {
        Decoder::with_data_fields(FIELDS_MAX, self.data_fields())
    }

    /// The message rules for the conformance analysis.
    pub(crate) fn rules(self) -> Rules {
        self.custom.map_or_else(
            || Rules::standard(rules_version(self.version)),
            |custom| custom.rules.clone(),
        )
    }

    /// Whether the order messages and their fields have the standard meaning. If not, the order
    /// forms, the blotter, and the reply actions would show or send wrong data.
    pub fn standard_orders(self) -> bool {
        self.custom.is_none_or(|custom| custom.standard_orders)
    }

    pub fn require_standard_orders(self) -> Result<()> {
        if self.standard_orders() {
            return Ok(());
        }
        Err(invalid(
            "The dictionary of this session gives the order messages or fields another meaning. \
             Use Raw FIX to send its messages.",
        ))
    }

    /// Whether `number` has the same name as in the standard dictionary.
    pub fn keeps_field(self, number: u32) -> bool {
        self.custom
            .is_none_or(|custom| same_field(custom.dictionary, self.version, number))
    }
}

/// The rules that a recording was captured with. The digest names a loaded dictionary.
pub(crate) fn recorded_rules(header: &fixreagent::RecordingHeader) -> Rules {
    recorded_dialect(header).map_or_else(|| Rules::standard(header.version), Dialect::rules)
}

/// The loaded dictionary that a recording was captured with. `None` stands for a standard one.
pub(crate) fn recorded_dialect(header: &fixreagent::RecordingHeader) -> Option<Dialect> {
    loaded(&header.profile)
        .filter(|custom| custom.rules.version() == header.version)
        .map(|custom| Dialect {
            version: custom.validator.version(),
            custom: Some(custom),
        })
}

pub(crate) fn rules_version(version: Version) -> fixreagent::Version {
    match version {
        Version::Fix42 => fixreagent::Version::Fix42,
        Version::Fix43 => fixreagent::Version::Fix43,
        Version::Fix44 => fixreagent::Version::Fix44,
    }
}

fn load_custom(version: Version, xml: &str) -> std::result::Result<&'static Custom, String> {
    if xml.len() > XML_MAX {
        return Err("the file is larger than 4 MiB".into());
    }
    let xml = xml.trim_start_matches('\u{feff}');
    let rules = Rules::quickfix(rules_version(version), xml)?;
    if let Some(custom) = loaded(rules.digest()) {
        return Ok(custom);
    }
    // Every check comes before the first leak.
    let plan = Plan::new(rules.dictionary())?;
    let mut known = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(custom) = known.get(rules.digest()) {
        return Ok(custom);
    }
    let dictionary: &'static Dictionary =
        Box::leak(Box::new(plan.leak(version, rules.dictionary())));
    let custom: &'static Custom = Box::leak(Box::new(Custom {
        dictionary,
        validator: VenueDictionary::complete(version, dictionary),
        xml: xml.to_owned(),
        standard_orders: standard_orders(dictionary, version),
        rules,
    }));
    known.insert(custom.rules.digest().to_owned(), custom);
    Ok(custom)
}

fn same_field(dict: &Dictionary, version: Version, number: u32) -> bool {
    // FIX 4.2 tables name tag 32 either way.
    let plain = |name: &str| name.replace("LastShares", "LastQty").to_ascii_lowercase();
    match (dict.field(number), version.dictionary().field(number)) {
        (Some(ours), Some(standard)) => plain(ours.name) == plain(standard.name),
        _ => false,
    }
}

fn standard_orders(dict: &Dictionary, version: Version) -> bool {
    // FIX 4.3 and FIX 4.4 name 35=AC with and without this suffix.
    let plain = |name: &str| name.replace("Request", "").to_ascii_lowercase();
    let messages = ORDER_MESSAGES.into_iter().all(|(kind, name)| {
        dict.message(kind)
            .is_none_or(|message| plain(message.name) == plain(name))
    });
    let any = dict.message("D").is_some() || dict.message("8").is_some();
    let needed = ORDER_FIELDS_NEEDED
        .into_iter()
        .all(|number| dict.field(number).is_some());
    let standard = version.dictionary();
    let fields = order_fields(version).into_iter().all(|number| {
        let (Some(ours), Some(known)) = (dict.field(number), standard.field(number)) else {
            return true;
        };
        same_field(dict, version, number) && same_values(ours, known)
    });
    any && needed && messages && fields
}

/// Every field of the standard order messages, with the fields of their groups.
pub(crate) fn order_fields(version: Version) -> BTreeSet<u32> {
    fn add(group: &GroupDef<'_>, fields: &mut BTreeSet<u32>) {
        fields.insert(group.count_tag);
        for member in group.members {
            match member {
                Member::Field(number) => {
                    fields.insert(*number);
                }
                Member::Group(group) => add(group, fields),
            }
        }
    }
    let mut fields = BTreeSet::new();
    for (kind, _) in ORDER_MESSAGES {
        if let Some(message) = version.dictionary().message(kind) {
            fields.extend(message.body.required.iter().chain(message.body.optional));
            for group in message.body.groups {
                add(group, &mut fields);
            }
        }
    }
    fields
}

/// Whether the codes keep their meaning. A venue can keep the name of `OrdType` and swap Market and
/// Limit. A description that is not the standard one, apart from its case, punctuation and the
/// words that [`meaning`] ignores, counts as another meaning. A code without a description is taken
/// as standard.
fn same_values(ours: &FieldDef, standard: &FieldDef) -> bool {
    let plain = |name: &str| words(name).concat();
    ours.values.iter().all(|value| {
        let Some(known) = standard.values.iter().find(|v| v.value == value.value) else {
            return true;
        };
        // The public QuickFIX files describe the Boolean codes with these words.
        let boolean = matches!(
            (value.value, plain(value.name).as_str()),
            ("Y", "yes") | ("N", "no")
        );
        boolean
            || value.name == value.value
            || plain(value.name) == plain(known.name)
            || meaning(value.name) == meaning(known.name)
    })
}

/// The words of a description without `order`, and with one spelling of `till`.
fn meaning(name: &str) -> Vec<String> {
    let mut words = words(name);
    words.retain(|word| !matches!(word.as_str(), "order" | "orders"));
    for word in &mut words {
        if matches!(word.as_str(), "til" | "until") {
            "till".clone_into(word);
        }
    }
    words
}

/// The lower-case words of `PARTIALLY_FILLED`, `PartiallyFilled` or `Partially filled`.
fn words(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut last = ' ';
    for letter in name.chars() {
        if letter.is_ascii_alphanumeric() {
            let starts = !last.is_ascii_alphanumeric()
                || (letter.is_ascii_uppercase() && last.is_ascii_lowercase());
            if starts {
                out.push(String::new());
            }
            if let Some(word) = out.last_mut() {
                word.push(letter.to_ascii_lowercase());
            }
        }
        last = letter;
    }
    out
}

/// A dictionary with its components expanded, before it is leaked.
struct Plan {
    fields: Vec<(u32, FieldType)>,
    messages: Vec<Body>,
    header: Body,
    trailer: Body,
    data_pairs: Vec<(u32, u32)>,
}

#[derive(Default)]
struct Body {
    required: BTreeSet<u32>,
    optional: BTreeSet<u32>,
    groups: Vec<Group>,
}

struct Group {
    count_tag: u32,
    members: Vec<Node>,
}

enum Node {
    Field(u32),
    Group(Group),
}

type Problem<T> = std::result::Result<T, String>;

fn check_messages(source: &fixreagent::Dictionary) -> Problem<()> {
    // Without them, the conformance checks would report each Logon as an unknown message.
    for (kind, name) in SESSION_MESSAGES {
        if !source.messages.contains_key(kind) {
            return Err(format!(
                "the session message {name} ({kind}) is missing. Add the session messages, \
                 as in the QuickFIX dictionaries"
            ));
        }
    }
    for kind in source.messages.keys() {
        if kind.len() > 16 || !kind.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(format!(
                "message type {kind} is not 1 to 16 letters or digits"
            ));
        }
    }
    Ok(())
}

impl Plan {
    fn new(source: &fixreagent::Dictionary) -> Problem<Self> {
        let fields = source
            .fields
            .iter()
            .map(|(tag, field)| {
                field_type(&field.kind)
                    .map(|ty| (*tag, ty))
                    .ok_or_else(|| format!("field {tag} has the unsupported type {}", field.kind))
            })
            .collect::<Problem<Vec<_>>>()?;
        let body = |members: &[Source]| {
            let mut body = Body::default();
            body.add(source, members, true)?;
            Ok::<_, String>(body)
        };
        let header = body(&source.header)?;
        let trailer = body(&source.trailer)?;
        for (number, name) in SESSION_FIELDS {
            let section = if number == tag::CHECK_SUM {
                &trailer
            } else {
                &header
            };
            if !section.contains(number) {
                return Err(format!(
                    "the header or the trailer has no {name} ({number})"
                ));
            }
        }
        for number in SESSION_FLAGS {
            if source
                .fields
                .get(&number)
                .is_some_and(|field| field.kind != "BOOLEAN")
            {
                return Err(format!(
                    "tag {number} must have the type BOOLEAN, because the session layer reads it"
                ));
            }
        }
        check_messages(source)?;
        // A tag that the dictionary does not define keeps its standard wire form.
        let defines = |number| source.fields.contains_key(number);
        let mut data_pairs: Vec<(u32, u32)> = source
            .lengths
            .iter()
            .map(|(len, data)| (*len, *data))
            .collect();
        data_pairs.extend(
            tag::DATA_FIELDS
                .iter()
                .filter(|(length, data)| !defines(length) && !defines(data)),
        );
        Ok(Self {
            fields,
            messages: source
                .messages
                .values()
                .map(|message| body(&message.members))
                .collect::<Problem<_>>()?,
            header,
            trailer,
            data_pairs,
        })
    }

    fn leak(self, version: Version, source: &fixreagent::Dictionary) -> Dictionary {
        let fields = self
            .fields
            .into_iter()
            .zip(source.fields.values())
            .map(|((tag, ty), field)| FieldDef {
                tag,
                name: text(&field.name),
                ty,
                values: list(
                    field
                        .values
                        .iter()
                        .map(|(value, name)| EnumValue {
                            value: text(value),
                            name: text(name),
                        })
                        .collect(),
                ),
            })
            .collect();
        // Both maps are sorted by key, as the tables must be.
        let messages = self
            .messages
            .into_iter()
            .zip(&source.messages)
            .map(|(body, (kind, message))| MessageDef {
                msg_type: text(kind),
                name: text(&message.name),
                body: body.leak(),
            })
            .collect();
        Dictionary {
            begin_string: version.begin_string(),
            fields: list(fields),
            messages: list(messages),
            header: self.header.leak(),
            trailer: self.trailer.leak(),
            data_pairs: list(self.data_pairs),
        }
    }
}

impl Body {
    fn contains(&self, number: u32) -> bool {
        self.required.contains(&number) || self.optional.contains(&number)
    }

    /// Adds `members`. A field of an optional component is optional.
    fn add(
        &mut self,
        source: &fixreagent::Dictionary,
        members: &[Source],
        required: bool,
    ) -> Problem<()> {
        for member in members {
            let (number, needed) = match member {
                Source::Field(number, needed) => (*number, *needed),
                Source::Group(number, needed, children) => {
                    self.groups.push(Group::new(source, *number, children)?);
                    (*number, *needed)
                }
                Source::Component(name, needed) => {
                    self.add(source, component(source, name)?, required && *needed)?;
                    continue;
                }
            };
            if required && needed {
                self.optional.remove(&number);
                self.required.insert(number);
            } else if !self.required.contains(&number) {
                self.optional.insert(number);
            }
        }
        Ok(())
    }

    fn leak(self) -> Section {
        Section {
            required: list(self.required.into_iter().collect()),
            optional: list(self.optional.into_iter().collect()),
            groups: list(self.groups.into_iter().map(Group::leak).collect()),
        }
    }
}

impl Group {
    fn new(source: &fixreagent::Dictionary, count_tag: u32, children: &[Source]) -> Problem<Self> {
        let mut members = Vec::new();
        Self::add(source, children, &mut members)?;
        // The first field starts each entry, so the decoder cannot read a group without it.
        if !matches!(members.first(), Some(Node::Field(_))) {
            return Err(format!("group {count_tag} must start with a field"));
        }
        Ok(Self { count_tag, members })
    }

    fn add(
        source: &fixreagent::Dictionary,
        children: &[Source],
        members: &mut Vec<Node>,
    ) -> Problem<()> {
        for child in children {
            match child {
                Source::Field(number, _) => members.push(Node::Field(*number)),
                Source::Group(number, _, nested) => {
                    members.push(Node::Group(Self::new(source, *number, nested)?));
                }
                Source::Component(name, _) => Self::add(source, component(source, name)?, members)?,
            }
        }
        Ok(())
    }

    fn leak(self) -> &'static GroupDef<'static> {
        let members = self
            .members
            .into_iter()
            .map(|node| match node {
                Node::Field(number) => Member::Field(number),
                Node::Group(group) => Member::Group(group.leak()),
            })
            .collect();
        Box::leak(Box::new(GroupDef {
            count_tag: self.count_tag,
            members: list(members),
        }))
    }
}

fn component<'a>(source: &'a fixreagent::Dictionary, name: &str) -> Problem<&'a [Source]> {
    source
        .components
        .get(name)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("undefined component {name}"))
}

fn text(value: &str) -> &'static str {
    Box::leak(value.to_owned().into_boxed_str())
}

fn list<T>(items: Vec<T>) -> &'static [T] {
    Box::leak(items.into_boxed_slice())
}

/// The type of a QuickFIX field. The parser of the XML accepts a few more names than the tables.
fn field_type(kind: &str) -> Option<FieldType> {
    Some(match kind {
        "XMLDATA" => FieldType::Data,
        "TAGNUM" => FieldType::Int,
        "MULTIPLECHARVALUE" => FieldType::MultipleValueString,
        "TIME" => FieldType::UtcTimestamp,
        "DATE" => FieldType::LocalMktDate,
        other => return FieldType::from_name(other),
    })
}

#[cfg(test)]
pub(crate) mod tests;
