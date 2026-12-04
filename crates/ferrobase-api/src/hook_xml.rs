//! Go-compatible `encoding/xml` encoder behind
//! [`HookResponseExt::set_xml`](crate::HookResponseExt::set_xml).
//!
//! PocketBase's `e.XML` (`tools/router/event.go:221-227`) writes Go's
//! `xml.Header` and then `xml.NewEncoder().Encode(data)`. This module
//! reproduces the bytes Go's encoder emits for the value shapes serde can
//! express:
//!
//! | serde shape | XML |
//! |---|---|
//! | struct field / map entry | child element named after the field |
//! | `@`-prefixed field (or map key) | attribute of the enclosing element |
//! | `Option::None` | omitted, Go's `omitempty` for a nil value |
//! | sequence / tuple | one repeated element per item; an empty one emits nothing |
//! | map | one child per entry, sorted by key |
//! | scalar | escaped character data |
//!
//! Booleans, integers and floats use Go's spelling: `true`/`false`, `42`, `1`
//! (a whole `float64` has no decimal point), `1.5`, `1e+06` — that is Go's
//! `strconv.FormatFloat(value, 'g', -1, 64)` (shortest round-trip). Text and
//! attribute values use Go's `EscapeText` entities (`&amp;`, `&lt;`, `&gt;`,
//! `&#34;`, `&#39;`, `&#x9;`, `&#xA;`, `&#xD;`; invalid code points become
//! U+FFFD) instead of the `&quot;`/`&apos;` spelling. Elements are never
//! self-closed, so an empty element is `<name></name>`, matching Go's writer.
//!
//! # Roots and top-level sequences
//!
//! Go's encoder emits one element per top-level item, so a slice value has
//! several sibling root elements rather than one wrapper element, and this
//! module does the same. Only a value that renders nothing at all (`None`, a
//! unit, an empty sequence) falls back to a single empty `root` element.
//!
//! Element and attribute names are checked minimally: an empty name, or one
//! containing a space, `<`, `&` or a control character, is an [`XmlError`]
//! instead of an invalid document. Go trusts the caller here and emits whatever
//! the struct declares.
//!
//! # The one difference
//!
//! Go derives the root element's name from the marshaled type's name (or its
//! `XMLName` field). Rust has no type-name reflection, so [`to_xml`] takes the
//! root name explicitly; that argument is the only difference from a Go
//! `xml.Marshal` of an equivalent value. Maps are an extension: Go's
//! `encoding/xml` rejects map values outright, so the sorted-key layout above
//! is the documented Ferrobase shape rather than a Go byte comparison.

use std::collections::BTreeMap;
use std::fmt;

use quick_xml::Writer;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use serde::Serialize;
use serde::ser::{
    self, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
    SerializeTupleStruct, SerializeTupleVariant, Serializer,
};

/// Go's `xml.Header` (`encoding/xml/xml.go`): the declaration plus a newline.
pub const XML_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";

/// Error returned when a value cannot be rendered as an XML document.
///
/// It implements [`serde::ser::Error`], so a failing `Serialize` implementation
/// surfaces its own message here; the response helpers turn it into the
/// handler's error before storing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlError(String);

impl XmlError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for XmlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for XmlError {}

impl ser::Error for XmlError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self(message.to_string())
    }
}

impl From<std::io::Error> for XmlError {
    fn from(error: std::io::Error) -> Self {
        Self(error.to_string())
    }
}

/// Encodes `value` as the XML document `e.XML` would answer with.
///
/// `root` names the document's root element (Go's type-name reflection stand-in)
/// and `value` is rendered with the mapping described in the [module
/// documentation](self).
///
/// A top-level sequence renders one element per item, so — exactly like Go's
/// encoder for a slice — the result can have several sibling root elements. A
/// value that renders no element at all (`None`, a unit, an empty sequence)
/// falls back to the single empty `root` element.
pub fn to_xml<T>(root: &str, value: &T) -> Result<String, XmlError>
where
    T: Serialize + ?Sized,
{
    validate_xml_name(root, "root element")?;
    let mut nodes = value.serialize(ElementSerializer::new(root))?;
    if nodes.is_empty() {
        nodes.push(Element::empty(root));
    }
    let mut writer = Writer::new(XML_HEADER.as_bytes().to_vec());
    for node in &nodes {
        write_element(&mut writer, node)?;
    }
    String::from_utf8(writer.into_inner())
        .map_err(|_| XmlError::new("the XML encoder produced invalid UTF-8"))
}

/// One element in the pending document tree.
///
/// The tree is buffered before rendering because Go emits every attribute in
/// the start tag even when the struct field that owns it is declared after a
/// child element (`encoding/xml`'s `marshalStruct` runs an attribute pass and a
/// child pass), and because map entries need sorting.
#[derive(Debug, Default)]
struct Element {
    name: String,
    attributes: Vec<(String, String)>,
    children: Vec<Element>,
    text: Option<String>,
}

impl Element {
    fn text(name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            text: Some(text.into()),
            ..Self::default()
        }
    }

    fn empty(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }
}

/// Writes `element` and its subtree.
fn write_element(writer: &mut Writer<Vec<u8>>, element: &Element) -> Result<(), XmlError> {
    let mut start = BytesStart::new(element.name.as_str());
    for (name, value) in &element.attributes {
        let escaped = escape(value);
        // The byte-slice constructor stores the value verbatim; the `&str`
        // constructor would escape it with quick-xml's `&quot;`/`&apos;`
        // spelling instead of Go's `&#34;`/`&#39;`.
        start.push_attribute((name.as_bytes(), escaped.as_bytes()));
    }
    writer.write_event(Event::Start(start))?;
    if let Some(text) = &element.text {
        let escaped = escape(text);
        writer.write_event(Event::Text(BytesText::from_escaped(escaped)))?;
    }
    for child in &element.children {
        write_element(writer, child)?;
    }
    writer.write_event(Event::End(BytesEnd::new(element.name.as_str())))?;
    Ok(())
}

/// The single output hook a scalar serializer needs: how character data in
/// Go's spelling becomes that serializer's `Ok` value.
///
/// Every other scalar concern — which serde shapes are scalars and how a
/// `bool`, number, `char` or `&str` is spelled — is identical for the three
/// serializers and lives once in [`scalar_serializer_methods!`]. Only the
/// wrapping differs: [`ElementSerializer`] mints `<name>text</name>`,
/// [`AttributeSerializer`] answers `Some(text)` and [`KeySerializer`] answers
/// the text itself.
trait ScalarSink: Sized {
    type Ok;

    /// The output for character data.
    fn scalar<T: Into<String>>(self, text: T) -> Result<Self::Ok, XmlError>;

    /// The output for `None`; Go omits a nil value entirely.
    fn none(self) -> Result<Self::Ok, XmlError>;

    /// The output for a unit value.
    fn unit(self) -> Result<Self::Ok, XmlError>;
}

/// Writes the scalar half of every `Serializer` impl in this module.
///
/// The three serializers accept exactly the same scalar shapes and spell them
/// identically, so each `impl Serializer` pulls these in rather than repeating
/// the twenty bodies. The compound shapes differ per serializer, so those stay
/// in the impl that can actually render them.
macro_rules! scalar_serializer_methods {
    () => {
        fn serialize_bool(self, value: bool) -> Result<Self::Ok, Self::Error> {
            self.scalar(if value { "true" } else { "false" })
        }

        fn serialize_i8(self, value: i8) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_i16(self, value: i16) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_i32(self, value: i32) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_i64(self, value: i64) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_i128(self, value: i128) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_u8(self, value: u8) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_u16(self, value: u16) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_u32(self, value: u32) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_u64(self, value: u64) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_u128(self, value: u128) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_f32(self, value: f32) -> Result<Self::Ok, Self::Error> {
            self.scalar(go_shortest(&format!("{value:e}")))
        }

        fn serialize_f64(self, value: f64) -> Result<Self::Ok, Self::Error> {
            self.scalar(go_float64(value))
        }

        fn serialize_char(self, value: char) -> Result<Self::Ok, Self::Error> {
            self.scalar(value.to_string())
        }

        fn serialize_str(self, value: &str) -> Result<Self::Ok, Self::Error> {
            self.scalar(value)
        }

        fn serialize_bytes(self, value: &[u8]) -> Result<Self::Ok, Self::Error> {
            // Go renders a `[]byte` field as character data, replacing invalid
            // UTF-8 bytes with U+FFFD in `EscapeText`.
            self.scalar(String::from_utf8_lossy(value).into_owned())
        }

        fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
            self.none()
        }

        fn serialize_some<T>(self, value: &T) -> Result<Self::Ok, Self::Error>
        where
            T: ?Sized + Serialize,
        {
            value.serialize(self)
        }

        fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
            self.unit()
        }

        fn serialize_unit_struct(self, _name: &'static str) -> Result<Self::Ok, Self::Error> {
            self.unit()
        }

        fn serialize_unit_variant(
            self,
            _name: &'static str,
            _variant_index: u32,
            variant: &'static str,
        ) -> Result<Self::Ok, Self::Error> {
            self.scalar(variant)
        }

        fn serialize_newtype_struct<T>(
            self,
            _name: &'static str,
            value: &T,
        ) -> Result<Self::Ok, Self::Error>
        where
            T: ?Sized + Serialize,
        {
            // A newtype is transparent: the field's element name stays.
            value.serialize(self)
        }
    };
}

/// The compound shapes a scalar-only serializer rejects, each with the sink's
/// own wording.
///
/// `$error` is a `fn(&str) -> XmlError` that names the shape; `$ok` is the
/// serializer's `Ok` type, needed because the associated serializers are
/// [`ser::Impossible`].
macro_rules! scalar_only_shapes {
    ($ok:ty, $error:path) => {
        type SerializeSeq = ser::Impossible<$ok, XmlError>;
        type SerializeTuple = ser::Impossible<$ok, XmlError>;
        type SerializeTupleStruct = ser::Impossible<$ok, XmlError>;
        type SerializeTupleVariant = ser::Impossible<$ok, XmlError>;
        type SerializeMap = ser::Impossible<$ok, XmlError>;
        type SerializeStruct = ser::Impossible<$ok, XmlError>;
        type SerializeStructVariant = ser::Impossible<$ok, XmlError>;

        fn serialize_newtype_variant<T>(
            self,
            _name: &'static str,
            _variant_index: u32,
            _variant: &'static str,
            _value: &T,
        ) -> Result<Self::Ok, Self::Error>
        where
            T: ?Sized + Serialize,
        {
            Err($error("enum variant"))
        }

        fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
            Err($error("sequence"))
        }

        fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
            Err($error("tuple"))
        }

        fn serialize_tuple_struct(
            self,
            _name: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeTupleStruct, Self::Error> {
            Err($error("tuple struct"))
        }

        fn serialize_tuple_variant(
            self,
            _name: &'static str,
            _variant_index: u32,
            _variant: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeTupleVariant, Self::Error> {
            Err($error("enum variant"))
        }

        fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
            Err($error("map"))
        }

        fn serialize_struct(
            self,
            _name: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeStruct, Self::Error> {
            Err($error("struct"))
        }

        fn serialize_struct_variant(
            self,
            _name: &'static str,
            _variant_index: u32,
            _variant: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeStructVariant, Self::Error> {
            Err($error("enum variant"))
        }
    };
}

/// Renders one element-valued item under `name`.
struct ElementSerializer {
    name: String,
}

impl ElementSerializer {
    fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

impl ScalarSink for ElementSerializer {
    type Ok = Vec<Element>;

    fn scalar<T: Into<String>>(self, text: T) -> Result<Self::Ok, XmlError> {
        Ok(vec![Element::text(self.name, text)])
    }

    fn none(self) -> Result<Self::Ok, XmlError> {
        // Go skips a nil value entirely; no element is emitted for it.
        Ok(Vec::new())
    }

    fn unit(self) -> Result<Self::Ok, XmlError> {
        Ok(vec![Element::empty(self.name)])
    }
}

impl Serializer for ElementSerializer {
    type Ok = Vec<Element>;
    type Error = XmlError;

    type SerializeSeq = SeqSerializer;
    type SerializeTuple = SeqSerializer;
    type SerializeTupleStruct = SeqSerializer;
    type SerializeTupleVariant = TupleVariantSerializer;
    type SerializeMap = MapSerializer;
    type SerializeStruct = StructSerializer;
    type SerializeStructVariant = StructVariantSerializer;

    scalar_serializer_methods!();

    fn serialize_newtype_variant<T>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        validate_xml_name(variant, "element")?;
        let children = value.serialize(ElementSerializer::new(variant))?;
        Ok(vec![Element {
            name: self.name,
            children,
            ..Element::default()
        }])
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Ok(SeqSerializer {
            name: self.name,
            nodes: Vec::new(),
        })
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        self.serialize_seq(None)
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        self.serialize_seq(None)
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        validate_xml_name(variant, "element")?;
        Ok(TupleVariantSerializer {
            name: self.name,
            variant,
            children: Vec::new(),
        })
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(MapSerializer {
            name: self.name,
            key: None,
            attributes: BTreeMap::new(),
            children: BTreeMap::new(),
        })
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Ok(StructSerializer {
            name: self.name,
            attributes: Vec::new(),
            children: Vec::new(),
        })
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        validate_xml_name(variant, "element")?;
        Ok(StructVariantSerializer {
            name: self.name,
            inner: StructSerializer {
                name: variant.to_owned(),
                attributes: Vec::new(),
                children: Vec::new(),
            },
        })
    }
}

/// Renders a sequence (or tuple) as one repeated element per item.
struct SeqSerializer {
    name: String,
    nodes: Vec<Element>,
}

impl SeqSerializer {
    fn push<T>(&mut self, value: &T) -> Result<(), XmlError>
    where
        T: ?Sized + Serialize,
    {
        let nodes = value.serialize(ElementSerializer::new(self.name.clone()))?;
        self.nodes.extend(nodes);
        Ok(())
    }
}

impl SerializeSeq for SeqSerializer {
    type Ok = Vec<Element>;
    type Error = XmlError;

    fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.push(value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(self.nodes)
    }
}

impl SerializeTuple for SeqSerializer {
    type Ok = Vec<Element>;
    type Error = XmlError;

    fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.push(value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(self.nodes)
    }
}

impl SerializeTupleStruct for SeqSerializer {
    type Ok = Vec<Element>;
    type Error = XmlError;

    fn serialize_field<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.push(value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(self.nodes)
    }
}

/// Renders a tuple enum variant as repeated variant-named children.
struct TupleVariantSerializer {
    name: String,
    variant: &'static str,
    children: Vec<Element>,
}

impl SerializeTupleVariant for TupleVariantSerializer {
    type Ok = Vec<Element>;
    type Error = XmlError;

    fn serialize_field<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let nodes = value.serialize(ElementSerializer::new(self.variant))?;
        self.children.extend(nodes);
        Ok(())
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(vec![Element {
            name: self.name,
            children: self.children,
            ..Element::default()
        }])
    }
}

/// Renders a struct (or a map, which shares the field/attribute layout).
struct StructSerializer {
    name: String,
    attributes: Vec<(String, String)>,
    children: Vec<Element>,
}

impl StructSerializer {
    fn field<T>(&mut self, key: &'static str, value: &T) -> Result<(), XmlError>
    where
        T: ?Sized + Serialize,
    {
        match attribute_name(key) {
            Some(attribute) => {
                validate_xml_name(attribute, "attribute")?;
                if let Some(text) = value.serialize(AttributeSerializer)? {
                    self.attributes.push((attribute.to_owned(), text));
                }
            }
            None => {
                validate_xml_name(key, "element")?;
                let nodes = value.serialize(ElementSerializer::new(key))?;
                self.children.extend(nodes);
            }
        }
        Ok(())
    }

    /// The single element this struct renders.
    fn finish(self) -> Vec<Element> {
        vec![Element {
            name: self.name,
            attributes: self.attributes,
            children: self.children,
            text: None,
        }]
    }
}

impl SerializeStruct for StructSerializer {
    type Ok = Vec<Element>;
    type Error = XmlError;

    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.field(key, value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(self.finish())
    }
}

/// Renders a struct enum variant as one variant-named child of the field
/// element.
struct StructVariantSerializer {
    name: String,
    inner: StructSerializer,
}

impl SerializeStructVariant for StructVariantSerializer {
    type Ok = Vec<Element>;
    type Error = XmlError;

    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.inner.field(key, value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(vec![Element {
            name: self.name,
            children: self.inner.finish(),
            ..Element::default()
        }])
    }
}

/// Renders a map as one element: `@` entries become attributes, the rest
/// children sorted by key.
struct MapSerializer {
    name: String,
    key: Option<String>,
    attributes: BTreeMap<String, String>,
    children: BTreeMap<String, Vec<Element>>,
}

impl SerializeMap for MapSerializer {
    type Ok = Vec<Element>;
    type Error = XmlError;

    fn serialize_key<T>(&mut self, key: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.key = Some(key.serialize(KeySerializer)?);
        Ok(())
    }

    fn serialize_value<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let key = self
            .key
            .take()
            .ok_or_else(|| XmlError::new("a map value was serialized without a key"))?;
        match attribute_name(&key) {
            Some(attribute) => {
                validate_xml_name(attribute, "attribute")?;
                if let Some(text) = value.serialize(AttributeSerializer)? {
                    self.attributes.insert(attribute.to_owned(), text);
                }
            }
            None => {
                validate_xml_name(&key, "element")?;
                let nodes = value.serialize(ElementSerializer::new(key.as_str()))?;
                self.children.entry(key).or_default().extend(nodes);
            }
        }
        Ok(())
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        Ok(vec![Element {
            name: self.name,
            attributes: self.attributes.into_iter().collect(),
            children: self.children.into_values().flatten().collect(),
            text: None,
        }])
    }
}

/// The attribute name for an `@`-prefixed serde field name or map key.
fn attribute_name(key: &str) -> Option<&str> {
    key.strip_prefix('@')
}

/// Renders a scalar as attribute text; `None` means "omit the attribute".
struct AttributeSerializer;

impl ScalarSink for AttributeSerializer {
    type Ok = Option<String>;

    fn scalar<T: Into<String>>(self, text: T) -> Result<Self::Ok, XmlError> {
        Ok(Some(text.into()))
    }

    fn none(self) -> Result<Self::Ok, XmlError> {
        Ok(None)
    }

    fn unit(self) -> Result<Self::Ok, XmlError> {
        Ok(Some(String::new()))
    }
}

impl Serializer for AttributeSerializer {
    type Ok = Option<String>;
    type Error = XmlError;

    scalar_only_shapes!(Option<String>, attribute_shape_error);
    scalar_serializer_methods!();
}

/// The `@`-field spelling for a rejected compound shape.
fn attribute_shape_error(shape: &str) -> XmlError {
    match shape {
        "enum variant" => {
            XmlError::new("an `@`-prefixed field must serialize as a scalar, not an enum variant")
        }
        _ => not_scalar(shape),
    }
}

/// Renders a map key as the element name (`@` keys become attribute names).
struct KeySerializer;

impl ScalarSink for KeySerializer {
    type Ok = String;

    fn scalar<T: Into<String>>(self, text: T) -> Result<Self::Ok, XmlError> {
        Ok(text.into())
    }

    fn none(self) -> Result<Self::Ok, XmlError> {
        Err(XmlError::new("a map key must not be null"))
    }

    fn unit(self) -> Result<Self::Ok, XmlError> {
        Err(XmlError::new("a map key must serialize as a scalar"))
    }
}

impl Serializer for KeySerializer {
    type Ok = String;
    type Error = XmlError;

    scalar_only_shapes!(String, key_shape_error);
    scalar_serializer_methods!();
}

/// Every compound shape is rejected with the same wording for a map key.
fn key_shape_error(_shape: &str) -> XmlError {
    XmlError::new("a map key must serialize as a scalar")
}

fn not_scalar(shape: &str) -> XmlError {
    XmlError::new(format!(
        "an `@`-prefixed field must serialize as a scalar, not a {shape}"
    ))
}

/// Rejects names that would render an invalid document.
///
/// This is the minimal check, not a full XML `Name` grammar: a name must be
/// non-empty and must not contain a space, `<`, `&` or a control character.
/// Go's `encoding/xml` trusts the caller and emits whatever the struct
/// declares; Ferrobase refuses the obvious breaks instead.
///
/// `kind` names what is being checked (`"root element"`, `"element"`,
/// `"attribute"`) so the error points at the offending declaration.
fn validate_xml_name(name: &str, kind: &str) -> Result<(), XmlError> {
    if name.is_empty() {
        return Err(XmlError::new(format!("the XML {kind} name is empty")));
    }
    for character in name.chars() {
        let rejected = match character {
            ' ' => "a space",
            '<' => "`<`",
            '&' => "`&`",
            character if character.is_control() => "a control character",
            _ => continue,
        };
        return Err(XmlError::new(format!(
            "the XML {kind} name {name:?} must not contain {rejected}"
        )));
    }
    Ok(())
}

/// Go's `strconv.FormatFloat(value, 'g', -1, 64)`.
fn go_float64(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Inf"
        } else {
            "+Inf"
        }
        .to_owned();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    go_shortest(&format!("{value:e}"))
}

/// Rewrites Rust's shortest scientific form (`1.5e0`, `1e6`) as Go's `'g'`
/// output: decimal notation while the decimal exponent is in `-4..6`, otherwise
/// Go's exponent spelling with a sign and at least two digits.
fn go_shortest(scientific: &str) -> String {
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("Rust's LowerExp always writes an exponent");
    let exponent: i32 = exponent
        .parse()
        .expect("Rust's LowerExp always writes an i32 exponent");
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(mantissa) => ("-", mantissa),
        None => ("", mantissa),
    };
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let point = exponent + 1;
    let digit_count = digits.len() as i32;

    let mut out = String::with_capacity(scientific.len() + 2);
    out.push_str(sign);
    if !(-4..6).contains(&exponent) {
        let mut characters = digits.chars();
        out.push(characters.next().expect("a float always has one digit"));
        let rest: String = characters.collect();
        if !rest.is_empty() {
            out.push('.');
            out.push_str(&rest);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        let magnitude = exponent.unsigned_abs();
        if magnitude < 10 {
            out.push('0');
        }
        out.push_str(&magnitude.to_string());
    } else if point <= 0 {
        out.push_str("0.");
        for _ in point..0 {
            out.push('0');
        }
        out.push_str(&digits);
    } else if point >= digit_count {
        out.push_str(&digits);
        for _ in digit_count..point {
            out.push('0');
        }
    } else {
        out.push_str(&digits[..point as usize]);
        out.push('.');
        out.push_str(&digits[point as usize..]);
    }
    out
}

/// Go's `encoding/xml` text escaping (`EscapeText`).
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            character if is_in_character_range(character) => out.push(character),
            // Invalid XML code points become U+FFFD, like Go.
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

/// Go's `isInCharacterRange`.
fn is_in_character_range(character: char) -> bool {
    let code = character as u32;
    code == 0x09
        || code == 0x0A
        || code == 0x0D
        || (0x20..=0xD7FF).contains(&code)
        || (0xE000..=0xFFFD).contains(&code)
        || (0x10000..=0x10FFFF).contains(&code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every expected string in this module is the exact body a Go
    /// `xml.NewEncoder(...).Encode` of the equivalent struct produces, with the
    /// root renamed (the one documented difference; Go would use the type
    /// name). They were generated with Go 1.26.
    #[derive(Serialize)]
    struct Author {
        #[serde(rename = "@id")]
        id: u32,
        name: String,
    }

    #[derive(Serialize)]
    struct Post {
        #[serde(rename = "@lang")]
        lang: String,
        title: String,
        author: Author,
        subtitle: Option<String>,
        tags: Vec<String>,
        score: f64,
        whole: f64,
        count: i64,
        flag: bool,
    }

    #[test]
    fn go_golden_bytes_for_a_nested_struct_with_an_attribute_and_an_omitted_field() {
        let post = Post {
            lang: "en".to_owned(),
            title: "Hello & <world>".to_owned(),
            author: Author {
                id: 7,
                name: "Ada".to_owned(),
            },
            subtitle: None,
            tags: vec!["a".to_owned(), "b".to_owned()],
            score: 1.5,
            whole: 1.0,
            count: -42,
            flag: true,
        };

        assert_eq!(
            to_xml("post", &post).expect("the payload serializes"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <post lang=\"en\">\
             <title>Hello &amp; &lt;world&gt;</title>\
             <author id=\"7\"><name>Ada</name></author>\
             <tags>a</tags><tags>b</tags>\
             <score>1.5</score><whole>1</whole><count>-42</count><flag>true</flag>\
             </post>"
        );
    }

    #[test]
    fn go_golden_bytes_for_escaped_text_and_attribute_values() {
        #[derive(Serialize)]
        struct Escaped {
            #[serde(rename = "@note")]
            note: String,
            text: String,
        }

        let escaped = Escaped {
            note: "a\"b'c&d<e>f\tg\nh".to_owned(),
            text: "Tom & Jerry <\"q\"> 'x'".to_owned(),
        };

        assert_eq!(
            to_xml("escaped", &escaped).expect("the payload serializes"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <escaped note=\"a&#34;b&#39;c&amp;d&lt;e&gt;f&#x9;g&#xA;h\">\
             <text>Tom &amp; Jerry &lt;&#34;q&#34;&gt; &#39;x&#39;</text>\
             </escaped>"
        );
    }

    #[test]
    fn an_empty_sequence_and_an_empty_map_emit_no_child_elements() {
        #[derive(Serialize)]
        struct Empty {
            items: Vec<String>,
        }

        let expected = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<empty></empty>";
        assert_eq!(
            to_xml("empty", &Empty { items: Vec::new() }).expect("the payload serializes"),
            expected
        );
        assert_eq!(
            to_xml("empty", &serde_json::json!({ "items": [] })).expect("the payload serializes"),
            expected
        );
    }

    #[test]
    fn map_entries_render_as_children_sorted_by_key() {
        assert_eq!(
            to_xml(
                "sorted",
                &serde_json::json!({ "b": 2, "@id": "7", "a": 1, "c": true })
            )
            .expect("the payload serializes"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <sorted id=\"7\"><a>1</a><b>2</b><c>true</c></sorted>"
        );
    }

    #[test]
    fn floats_use_go_g_spelling() {
        #[derive(Serialize)]
        struct Numbers {
            whole: f64,
            half: f64,
            tiny: f64,
            million: f64,
            negative: i64,
        }

        let numbers = Numbers {
            whole: 1.0,
            half: 1.5,
            tiny: 0.00001,
            million: 1_000_000.0,
            negative: -42,
        };

        assert_eq!(
            to_xml("numbers", &numbers).expect("the payload serializes"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <numbers>\
             <whole>1</whole><half>1.5</half><tiny>1e-05</tiny>\
             <million>1e+06</million><negative>-42</negative>\
             </numbers>"
        );
    }

    #[test]
    fn a_none_root_still_emits_the_empty_root_element() {
        let none: Option<String> = None;
        assert_eq!(
            to_xml("response", &none).expect("the payload serializes"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<response></response>"
        );
    }

    #[test]
    fn an_empty_root_name_is_an_error() {
        let error = to_xml("", &true).expect_err("the root name is required");
        assert!(error.to_string().contains("root element name"));
    }

    #[test]
    fn a_top_level_sequence_renders_one_sibling_root_per_item() {
        // Go's encoder does the same for a slice: no synthetic wrapper element.
        assert_eq!(
            to_xml("item", &[1, 2]).expect("the payload serializes"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<item>1</item><item>2</item>"
        );
    }

    #[test]
    fn a_root_name_with_a_space_is_an_error() {
        let error = to_xml("not a name", &true).expect_err("spaces are not name characters");
        assert!(error.to_string().contains("root element name"), "{error}");
        assert!(error.to_string().contains("space"), "{error}");
    }

    #[test]
    fn a_field_name_with_an_invalid_character_is_an_error() {
        #[derive(Serialize)]
        struct Bad {
            #[serde(rename = "bad<name")]
            value: bool,
        }

        let error = to_xml("root", &Bad { value: true }).expect_err("`<` is not a name character");
        assert!(error.to_string().contains("element name"), "{error}");
        assert!(error.to_string().contains("bad<name"), "{error}");
    }

    #[test]
    fn an_empty_field_name_is_an_error() {
        #[derive(Serialize)]
        struct Empty {
            #[serde(rename = "")]
            value: bool,
        }

        let error = to_xml("root", &Empty { value: true }).expect_err("a name is required");
        assert!(
            error.to_string().contains("element name is empty"),
            "{error}"
        );
    }

    #[test]
    fn an_invalid_attribute_name_is_an_error() {
        #[derive(Serialize)]
        struct Bad {
            #[serde(rename = "@bad&name")]
            value: bool,
        }

        let error = to_xml("root", &Bad { value: true }).expect_err("`&` is not a name character");
        assert!(error.to_string().contains("attribute name"), "{error}");
    }

    #[test]
    fn a_control_character_in_a_name_is_an_error() {
        #[derive(Serialize)]
        struct Bad {
            #[serde(rename = "bad\u{1}name")]
            value: bool,
        }

        let error = to_xml("root", &Bad { value: true })
            .expect_err("control characters are not name characters");
        assert!(error.to_string().contains("control character"), "{error}");
    }

    #[test]
    fn an_invalid_map_key_is_an_error() {
        let error = to_xml("root", &serde_json::json!({ "bad key": 1 }))
            .expect_err("spaces are not name characters");
        assert!(error.to_string().contains("element name"), "{error}");
    }

    #[test]
    fn an_invalid_enum_variant_name_is_an_error() {
        #[derive(Serialize)]
        enum Choice {
            #[serde(rename = "bad name")]
            Value(bool),
        }

        #[derive(Serialize)]
        struct Holder {
            choice: Choice,
        }

        let error = to_xml(
            "root",
            &Holder {
                choice: Choice::Value(true),
            },
        )
        .expect_err("spaces are not name characters");
        assert!(error.to_string().contains("bad name"), "{error}");
    }
}
