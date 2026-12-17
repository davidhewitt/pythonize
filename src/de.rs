use pyo3::sync::PyOnceLock;
use pyo3::types::list::BoundListIterator;
use pyo3::{Bound, CastIntoError, Py, PyTypeInfo, intern, types::*};
use serde::Deserialize;
use serde::de::{self, IntoDeserializer};

use crate::error::{ErrorImpl, PythonizeError, Result};

#[cfg(feature = "arbitrary_precision")]
const TOKEN: &str = "$serde_json::private::Number";

/// Attempt to convert a Python object to an instance of `T`.
///
/// Generally this only supports Python types that match `serde`'s object model well:
/// - integers (including arbitrary precision integers if the `arbitrary_precision` feature is enabled)
/// - floats
/// - strings
/// - bytes
/// - `collections.abc.Sequence` instances (as serde sequences)
/// - `collections.abc.Mapping` instances (as serde maps)
/// - dataclasses (as serde maps)
pub fn depythonize<'a, 'py, T>(obj: &'a Bound<'py, PyAny>) -> Result<T>
where
    T: Deserialize<'a>,
{
    T::deserialize(&mut Depythonizer::from_object(obj))
}

/// A structure that deserializes Python objects into Rust values
pub struct Depythonizer<'a, 'py> {
    input: &'a Bound<'py, PyAny>,
}

impl<'a, 'py> Depythonizer<'a, 'py> {
    /// Create a deserializer from a Python object
    pub fn from_object(input: &'a Bound<'py, PyAny>) -> Self {
        Depythonizer { input }
    }

    fn sequence_access(&self, expected_len: Option<usize>) -> Result<PySequenceAccess<'a, 'py>> {
        let seq = self.input.cast::<PySequence>()?;
        let len = self.input.len()?;

        match expected_len {
            Some(expected) if expected != len => {
                Err(PythonizeError::incorrect_sequence_length(expected, len))
            }
            _ => Ok(PySequenceAccess::new(seq, len)),
        }
    }

    fn set_access(&self) -> Result<PySetAsSequence<'py>> {
        match self.input.cast::<PySet>() {
            Ok(set) => Ok(PySetAsSequence::from_set(set)),
            Err(e) => {
                if let Ok(f) = self.input.cast::<PyFrozenSet>() {
                    return Ok(PySetAsSequence::from_frozenset(f));
                }
                Err(e.into())
            }
        }
    }

    fn dict_access(&self) -> Result<PyMappingAccess<'py>> {
        PyMappingAccess::new(self.input.cast()?)
    }

    fn dataclass_access(&self) -> Result<Option<PyDataclassAccess<'py>>> {
        let Some(dc) = DataclassCandidate::try_new(self.input)? else {
            return Ok(None);
        };
        PyDataclassAccess::new(dc).map(Some)
    }

    fn deserialize_any_int<'de, V>(&self, int: &Bound<'_, PyInt>, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        if let Ok(x) = int.extract::<u128>() {
            if let Ok(x) = u8::try_from(x) {
                visitor.visit_u8(x)
            } else if let Ok(x) = u16::try_from(x) {
                visitor.visit_u16(x)
            } else if let Ok(x) = u32::try_from(x) {
                visitor.visit_u32(x)
            } else if let Ok(x) = u64::try_from(x) {
                visitor.visit_u64(x)
            } else {
                visitor.visit_u128(x)
            }
        } else if let Ok(x) = int.extract::<i128>() {
            if let Ok(x) = i8::try_from(x) {
                visitor.visit_i8(x)
            } else if let Ok(x) = i16::try_from(x) {
                visitor.visit_i16(x)
            } else if let Ok(x) = i32::try_from(x) {
                visitor.visit_i32(x)
            } else if let Ok(x) = i64::try_from(x) {
                visitor.visit_i64(x)
            } else {
                visitor.visit_i128(x)
            }
        } else {
            #[cfg(feature = "arbitrary_precision")]
            {
                visitor.visit_map(NumberDeserializer {
                    number: Some(int.to_string()),
                })
            }
            #[cfg(not(feature = "arbitrary_precision"))]
            {
                // Re-attempt to return the original error.
                let _: i128 = int.extract()?;
                unreachable!()
            }
        }
    }
}

macro_rules! deserialize_type {
    ($method:ident => $visit:ident) => {
        fn $method<V>(self, visitor: V) -> Result<V::Value>
        where
            V: de::Visitor<'de>,
        {
            visitor.$visit(self.input.extract()?)
        }
    };
}

impl<'de> de::Deserializer<'de> for &'_ mut Depythonizer<'_, '_> {
    type Error = PythonizeError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let obj = self.input;

        // First check for cases which are cheap to check due to pointer
        // comparison or bitflag checks
        if obj.is_none() {
            self.deserialize_unit(visitor)
        } else if obj.is_instance_of::<PyBool>() {
            self.deserialize_bool(visitor)
        } else if let Ok(x) = obj.cast::<PyInt>() {
            self.deserialize_any_int(x, visitor)
        } else if obj.is_instance_of::<PyList>() || obj.is_instance_of::<PyTuple>() {
            self.deserialize_tuple(obj.len()?, visitor)
        } else if obj.is_instance_of::<PyDict>() {
            self.deserialize_map(visitor)
        } else if obj.is_instance_of::<PyString>() {
            self.deserialize_str(visitor)
        }
        // Continue with cases which are slower to check because they go
        // through `isinstance` machinery
        else if obj.is_instance_of::<PyBytes>() || obj.is_instance_of::<PyByteArray>() {
            self.deserialize_bytes(visitor)
        } else if obj.is_instance_of::<PyFloat>() {
            self.deserialize_f64(visitor)
        } else if obj.is_instance_of::<PyFrozenSet>() || obj.is_instance_of::<PySet>() {
            self.deserialize_seq(visitor)
        } else if obj.cast::<PySequence>().is_ok() {
            self.deserialize_tuple(obj.len()?, visitor)
        } else if obj.cast::<PyMapping>().is_ok() {
            self.deserialize_map(visitor)
        } else if let Some(dc) = DataclassCandidate::try_new(obj)? {
            let mut map = PyDataclassAccess::new(dc)?;
            let value = visitor.visit_map(&mut map)?;
            map.end()?;
            Ok(value)
        } else {
            Err(obj.get_type().qualname().map_or_else(
                |_| PythonizeError::unsupported_type("unknown"),
                PythonizeError::unsupported_type,
            ))
        }
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_bool(self.input.is_truthy()?)
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let s = self.input.cast::<PyString>()?.to_cow()?;
        if s.chars().count() != 1 {
            return Err(PythonizeError::invalid_length_char());
        }
        visitor.visit_char(s.chars().next().unwrap())
    }

    deserialize_type!(deserialize_i8 => visit_i8);
    deserialize_type!(deserialize_i16 => visit_i16);
    deserialize_type!(deserialize_i32 => visit_i32);
    deserialize_type!(deserialize_i64 => visit_i64);
    deserialize_type!(deserialize_i128 => visit_i128);
    deserialize_type!(deserialize_u8 => visit_u8);
    deserialize_type!(deserialize_u16 => visit_u16);
    deserialize_type!(deserialize_u32 => visit_u32);
    deserialize_type!(deserialize_u64 => visit_u64);
    deserialize_type!(deserialize_u128 => visit_u128);
    deserialize_type!(deserialize_f32 => visit_f32);
    deserialize_type!(deserialize_f64 => visit_f64);

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let s = self.input.cast::<PyString>()?;
        visitor.visit_str(&s.to_cow()?)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let obj = self.input;

        if let Ok(b) = obj.cast::<PyBytes>() {
            visitor.visit_bytes(b.as_bytes())
        } else if let Ok(b) = obj.cast::<PyByteArray>() {
            visitor.visit_byte_buf(b.to_vec())
        } else {
            Err(CastIntoError::new(
                obj.clone(),
                PyTuple::new(
                    obj.py(),
                    [
                        PyBytes::type_object(obj.py()),
                        PyByteArray::type_object(obj.py()),
                    ],
                )
                .unwrap()
                .into_any(),
            )
            .into())
        }
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        if self.input.is_none() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        if self.input.is_none() {
            visitor.visit_unit()
        } else {
            Err(PythonizeError::msg("expected None"))
        }
    }

    fn deserialize_unit_struct<V>(self, _name: &'static str, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V>(self, _name: &'static str, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.sequence_access(None) {
            Ok(mut seq) => {
                let value = visitor.visit_seq(&mut seq)?;
                seq.end()?;
                Ok(value)
            }
            Err(e) => {
                // we allow sets to be deserialized as sequences, so try that
                if matches!(*e.inner, ErrorImpl::UnexpectedType(_)) {
                    if let Ok(mut set) = self.set_access() {
                        let value = visitor.visit_seq(&mut set)?;
                        set.end()?;
                        return Ok(value);
                    }
                }
                Err(e)
            }
        }
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let mut seq = self.sequence_access(Some(len))?;
        let value = visitor.visit_seq(&mut seq)?;
        seq.end()?;
        Ok(value)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let mut seq = self.sequence_access(Some(len))?;
        let value = visitor.visit_seq(&mut seq)?;
        seq.end()?;
        Ok(value)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        if let Some(mut map) = self.dataclass_access()? {
            let value = visitor.visit_map(&mut map)?;
            map.end()?;
            return Ok(value);
        }

        let mut map = self.dict_access()?;
        let value = visitor.visit_map(&mut map)?;
        map.end()?;
        Ok(value)
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let item = &self.input;
        if let Ok(s) = item.cast::<PyString>() {
            visitor.visit_enum(s.to_cow()?.into_deserializer())
        } else if let Ok(m) = item.cast::<PyMapping>() {
            // Get the enum variant from the mapping key
            if m.len()? != 1 {
                return Err(PythonizeError::invalid_length_enum());
            }
            let variant: Bound<PyString> = m
                .keys()?
                .get_item(0)?
                .cast_into::<PyString>()
                .map_err(|_| PythonizeError::dict_key_not_string())?;
            let value = m.get_item(&variant)?;
            visitor.visit_enum(PyEnumAccess::new(&value, variant))
        } else {
            Err(PythonizeError::invalid_enum_type())
        }
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let s = self
            .input
            .cast::<PyString>()
            .map_err(|_| PythonizeError::dict_key_not_string())?;
        visitor.visit_str(&s.to_cow()?)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

struct PySequenceAccess<'a, 'py> {
    seq: &'a Bound<'py, PySequence>,
    index: usize,
    len: usize,
}

impl<'a, 'py> PySequenceAccess<'a, 'py> {
    fn new(seq: &'a Bound<'py, PySequence>, len: usize) -> Self {
        Self { seq, index: 0, len }
    }

    /// Rejects elements the visitor did not consume, like `serde_json` does.
    fn end(self) -> Result<()> {
        if self.index >= self.len {
            Ok(())
        } else {
            Err(PythonizeError::msg(
                "not all sequence elements were consumed",
            ))
        }
    }
}

impl<'de> de::SeqAccess<'de> for PySequenceAccess<'_, '_> {
    type Error = PythonizeError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>>
    where
        T: de::DeserializeSeed<'de>,
    {
        if self.index < self.len {
            let item = self.seq.get_item(self.index)?;
            self.index += 1;
            seed.deserialize(&mut Depythonizer::from_object(&item))
                .map(Some)
        } else {
            Ok(None)
        }
    }
}

struct PySetAsSequence<'py> {
    iter: Bound<'py, PyIterator>,
}

impl<'py> PySetAsSequence<'py> {
    fn from_set(set: &Bound<'py, PySet>) -> Self {
        Self {
            iter: PyIterator::from_object(set).expect("set is always iterable"),
        }
    }

    fn from_frozenset(set: &Bound<'py, PyFrozenSet>) -> Self {
        Self {
            iter: PyIterator::from_object(set).expect("frozenset is always iterable"),
        }
    }

    /// Rejects elements the visitor did not consume, like `serde_json` does.
    fn end(mut self) -> Result<()> {
        match self.iter.next() {
            Some(Ok(_)) => Err(PythonizeError::msg("not all set elements were consumed")),
            Some(Err(e)) => Err(e.into()),
            None => Ok(()),
        }
    }
}

impl<'de> de::SeqAccess<'de> for PySetAsSequence<'_> {
    type Error = PythonizeError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>>
    where
        T: de::DeserializeSeed<'de>,
    {
        match self.iter.next() {
            Some(item) => seed
                .deserialize(&mut Depythonizer::from_object(&item?))
                .map(Some),
            None => Ok(None),
        }
    }
}

struct PyMappingAccess<'py> {
    items: BoundListIterator<'py>,
    current_value: Option<Bound<'py, PyAny>>,
}

impl<'py> PyMappingAccess<'py> {
    fn new(map: &Bound<'py, PyMapping>) -> Result<Self> {
        Ok(Self {
            items: map.items()?.into_iter(),
            current_value: None,
        })
    }

    /// Rejects elements the visitor did not consume, like `serde_json` does.
    fn end(mut self) -> Result<()> {
        if self.current_value.is_none() && self.items.next().is_none() {
            Ok(())
        } else {
            Err(PythonizeError::msg("not all mapping entries were consumed"))
        }
    }
}

impl<'de> de::MapAccess<'de> for PyMappingAccess<'_> {
    type Error = PythonizeError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>>
    where
        K: de::DeserializeSeed<'de>,
    {
        let Some(item) = self.items.next() else {
            return Ok(None);
        };

        let (key, value): (Bound<'_, PyAny>, Bound<'_, PyAny>) = item.extract()?;

        let key = seed.deserialize(&mut Depythonizer::from_object(&key))?;

        self.current_value = Some(value);

        Ok(Some(key))
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value>
    where
        V: de::DeserializeSeed<'de>,
    {
        let value = self.current_value.take().unwrap();

        seed.deserialize(&mut Depythonizer::from_object(&value))
    }
}

/// Intermediate structure used to denote that `obj` is a dataclass instance.
struct DataclassCandidate<'a, 'py> {
    obj: &'a Bound<'py, PyAny>,
}

impl<'a, 'py> DataclassCandidate<'a, 'py> {
    fn try_new(obj: &'a Bound<'py, PyAny>) -> Result<Option<Self>> {
        let ty = obj.get_type();
        if ty.hasattr(intern!(obj.py(), "__dataclass_fields__"))? {
            Ok(Some(Self { obj }))
        } else {
            Ok(None)
        }
    }
}

struct PyDataclassAccess<'py> {
    obj: Bound<'py, PyAny>,
    fields: Bound<'py, PyIterator>,
    current_name: Option<Bound<'py, PyString>>,
}

impl<'py> PyDataclassAccess<'py> {
    fn new(dc: DataclassCandidate<'_, 'py>) -> Result<Self> {
        static FIELDS: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

        let fields = FIELDS
            .import(dc.obj.py(), "dataclasses", "fields")?
            .call1((dc.obj,))?
            .try_iter()?;

        Ok(Self {
            obj: dc.obj.clone(),
            fields,
            current_name: None,
        })
    }

    /// Rejects elements the visitor did not consume, like `serde_json` does.
    fn end(mut self) -> Result<()> {
        if self.current_name.is_none() && self.fields.next().is_none() {
            Ok(())
        } else {
            Err(PythonizeError::msg(
                "not all dataclass fields were consumed",
            ))
        }
    }
}

impl<'de> de::MapAccess<'de> for PyDataclassAccess<'_> {
    type Error = PythonizeError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>>
    where
        K: de::DeserializeSeed<'de>,
    {
        let Some(field) = self.fields.next().transpose()? else {
            return Ok(None);
        };

        let name = field
            .getattr(intern!(self.obj.py(), "name"))?
            .cast_into::<PyString>()?;

        let key = seed.deserialize(&mut Depythonizer::from_object(name.as_any()))?;

        self.current_name = Some(name);

        Ok(Some(key))
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value>
    where
        V: de::DeserializeSeed<'de>,
    {
        let name = self.current_name.take().unwrap();
        let value = self.obj.getattr(&name)?;

        seed.deserialize(&mut Depythonizer::from_object(&value))
    }
}

struct PyEnumAccess<'a, 'py> {
    de: Depythonizer<'a, 'py>,
    variant: Bound<'py, PyString>,
}

impl<'a, 'py> PyEnumAccess<'a, 'py> {
    fn new(obj: &'a Bound<'py, PyAny>, variant: Bound<'py, PyString>) -> Self {
        Self {
            de: Depythonizer::from_object(obj),
            variant,
        }
    }
}

impl<'de> de::EnumAccess<'de> for PyEnumAccess<'_, '_> {
    type Error = PythonizeError;
    type Variant = Self;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant)>
    where
        V: de::DeserializeSeed<'de>,
    {
        let cow = self.variant.to_cow()?;
        let de: de::value::StrDeserializer<'_, PythonizeError> = cow.as_ref().into_deserializer();
        let val = seed.deserialize(de)?;
        Ok((val, self))
    }
}

impl<'de> de::VariantAccess<'de> for PyEnumAccess<'_, '_> {
    type Error = PythonizeError;

    fn unit_variant(self) -> Result<()> {
        Ok(())
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value>
    where
        T: de::DeserializeSeed<'de>,
    {
        seed.deserialize(&mut { self.de })
    }

    fn tuple_variant<V>(self, len: usize, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let mut seq = self.de.sequence_access(Some(len))?;
        let value = visitor.visit_seq(&mut seq)?;
        seq.end()?;
        Ok(value)
    }

    fn struct_variant<V>(self, _fields: &'static [&'static str], visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let mut map = self.de.dict_access()?;
        let value = visitor.visit_map(&mut map)?;
        map.end()?;
        Ok(value)
    }
}

// See serde_json
#[cfg(feature = "arbitrary_precision")]
struct NumberDeserializer {
    number: Option<String>,
}

#[cfg(feature = "arbitrary_precision")]
impl<'de> de::MapAccess<'de> for NumberDeserializer {
    type Error = PythonizeError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>>
    where
        K: de::DeserializeSeed<'de>,
    {
        if self.number.is_none() {
            return Ok(None);
        }
        seed.deserialize(TOKEN.into_deserializer()).map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value>
    where
        V: de::DeserializeSeed<'de>,
    {
        seed.deserialize(self.number.take().unwrap().into_deserializer())
    }
}

#[cfg(test)]
mod test {
    use std::{collections::HashMap, ffi::CStr};

    use super::*;
    use crate::error::ErrorImpl;
    use maplit::hashmap;
    use pyo3::{IntoPyObject, Python};
    use serde_json::{Value as JsonValue, json};

    fn test_de<T>(code: &CStr, expected: &T, expected_json: &JsonValue)
    where
        T: de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        Python::attach(|py| {
            let obj = py.eval(code, None, None).unwrap();
            test_de_with_obj(&obj, expected, expected_json);
        });
    }

    fn test_de_with_obj<T>(obj: &Bound<'_, PyAny>, expected: &T, expected_json: &JsonValue)
    where
        T: de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let actual: T = depythonize(obj).unwrap();
        assert_eq!(&actual, expected);

        let actual_json: JsonValue = depythonize(obj).unwrap();
        assert_eq!(&actual_json, expected_json);
    }

    #[test]
    fn test_empty_struct() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Empty;

        let expected = Empty;
        let expected_json = json!(null);
        let code = c"None";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_struct() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Struct {
            foo: String,
            bar: usize,
            baz: f32,
            qux: bool,
        }

        let expected = Struct {
            foo: "Foo".to_string(),
            bar: 8usize,
            baz: 45.23,
            qux: true,
        };
        let expected_json = json!({
            "foo": "Foo",
            "bar": 8,
            "baz": 45.23,
            "qux": true
        });
        let code = c"{'foo': 'Foo', 'bar': 8, 'baz': 45.23, 'qux': True}";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_struct_missing_key() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Struct {
            foo: String,
            bar: usize,
        }

        let code = c"{'foo': 'Foo'}";

        Python::attach(|py| {
            let locals = PyDict::new(py);
            let obj = py.eval(code, None, Some(&locals)).unwrap();
            assert!(matches!(
                *depythonize::<Struct>(&obj).unwrap_err().inner,
                ErrorImpl::Message(msg) if msg == "missing field `bar`"
            ));
        })
    }

    #[test]
    fn test_tuple_struct() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct TupleStruct(String, f64);

        let expected = TupleStruct("cat".to_string(), -10.05);
        let expected_json = json!(["cat", -10.05]);
        let code = c"('cat', -10.05)";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_tuple_too_long() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct TupleStruct(String, f64);

        let code = c"('cat', -10.05, 'foo')";

        Python::attach(|py| {
            let locals = PyDict::new(py);
            let obj = py.eval(code, None, Some(&locals)).unwrap();
            assert!(matches!(
                *depythonize::<TupleStruct>(&obj).unwrap_err().inner,
                ErrorImpl::IncorrectSequenceLength { expected, got } if expected == 2 && got == 3
            ));
        })
    }

    #[test]
    fn test_tuple_struct_from_pylist() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct TupleStruct(String, f64);

        let expected = TupleStruct("cat".to_string(), -10.05);
        let expected_json = json!(["cat", -10.05]);
        let code = c"['cat', -10.05]";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_tuple() {
        let expected = ("foo".to_string(), 5);
        let expected_json = json!(["foo", 5]);
        let code = c"('foo', 5)";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_tuple_from_pylist() {
        let expected = ("foo".to_string(), 5);
        let expected_json = json!(["foo", 5]);
        let code = c"['foo', 5]";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_vec_from_pyset() {
        let expected = vec!["foo".to_string()];
        let expected_json = json!(["foo"]);
        let code = c"{'foo'}";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_vec_from_pyfrozenset() {
        let expected = vec!["foo".to_string()];
        let expected_json = json!(["foo"]);
        let code = c"frozenset({'foo'})";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_vec() {
        let expected = vec![3, 2, 1];
        let expected_json = json!([3, 2, 1]);
        let code = c"[3, 2, 1]";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_vec_from_tuple() {
        let expected = vec![3, 2, 1];
        let expected_json = json!([3, 2, 1]);
        let code = c"(3, 2, 1)";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_hashmap() {
        let expected = hashmap! {"foo".to_string() => 4};
        let expected_json = json!({"foo": 4 });
        let code = c"{'foo': 4}";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_enum_variant() {
        #[derive(Debug, Deserialize, PartialEq)]
        enum Foo {
            Variant,
        }

        let expected = Foo::Variant;
        let expected_json = json!("Variant");
        let code = c"'Variant'";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_enum_tuple_variant() {
        #[derive(Debug, Deserialize, PartialEq)]
        enum Foo {
            Tuple(i32, String),
        }

        let expected = Foo::Tuple(12, "cat".to_string());
        let expected_json = json!({"Tuple": [12, "cat"]});
        let code = c"{'Tuple': [12, 'cat']}";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_enum_newtype_variant() {
        #[derive(Debug, Deserialize, PartialEq)]
        enum Foo {
            NewType(String),
        }

        let expected = Foo::NewType("cat".to_string());
        let expected_json = json!({"NewType": "cat" });
        let code = c"{'NewType': 'cat'}";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_enum_struct_variant() {
        #[derive(Debug, Deserialize, PartialEq)]
        enum Foo {
            Struct { foo: String, bar: usize },
        }

        let expected = Foo::Struct {
            foo: "cat".to_string(),
            bar: 25,
        };
        let expected_json = json!({"Struct": {"foo": "cat", "bar": 25 }});
        let code = c"{'Struct': {'foo': 'cat', 'bar': 25}}";
        test_de(code, &expected, &expected_json);
    }
    #[test]
    fn test_enum_untagged_tuple_variant() {
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(untagged)]
        enum Foo {
            Tuple(f32, char),
        }

        let expected = Foo::Tuple(12.0, 'c');
        let expected_json = json!([12.0, 'c']);
        let code = c"[12.0, 'c']";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_enum_untagged_newtype_variant() {
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(untagged)]
        enum Foo {
            NewType(String),
        }

        let expected = Foo::NewType("cat".to_string());
        let expected_json = json!("cat");
        let code = c"'cat'";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_enum_untagged_struct_variant() {
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(untagged)]
        enum Foo {
            Struct { foo: Vec<char>, bar: [u8; 4] },
        }

        let expected = Foo::Struct {
            foo: vec!['a', 'b', 'c'],
            bar: [2, 5, 3, 1],
        };
        let expected_json = json!({"foo": ["a", "b", "c"], "bar": [2, 5, 3, 1]});
        let code = c"{'foo': ['a', 'b', 'c'], 'bar': [2, 5, 3, 1]}";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_nested_type() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Foo {
            name: String,
            bar: Bar,
        }

        #[derive(Debug, Deserialize, PartialEq)]
        struct Bar {
            value: usize,
            variant: Baz,
        }

        #[derive(Debug, Deserialize, PartialEq)]
        enum Baz {
            Basic,
            Tuple(f32, u32),
        }

        let expected = Foo {
            name: "SomeFoo".to_string(),
            bar: Bar {
                value: 13,
                variant: Baz::Tuple(-1.5, 8),
            },
        };
        let expected_json =
            json!({"name": "SomeFoo", "bar": { "value": 13, "variant": { "Tuple": [-1.5, 8]}}});
        let code = c"{'name': 'SomeFoo', 'bar': {'value': 13, 'variant': {'Tuple': [-1.5, 8]}}}";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_int_limits() {
        Python::attach(|py| {
            // serde_json::Value supports u64 and i64 as maximum sizes
            let _: serde_json::Value = depythonize(&u8::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&u8::MIN.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&i8::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&i8::MIN.into_pyobject(py).unwrap()).unwrap();

            let _: serde_json::Value = depythonize(&u16::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&u16::MIN.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&i16::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&i16::MIN.into_pyobject(py).unwrap()).unwrap();

            let _: serde_json::Value = depythonize(&u32::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&u32::MIN.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&i32::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&i32::MIN.into_pyobject(py).unwrap()).unwrap();

            let _: serde_json::Value = depythonize(&u64::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&u64::MIN.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&i64::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: serde_json::Value = depythonize(&i64::MIN.into_pyobject(py).unwrap()).unwrap();

            let _: u128 = depythonize(&u128::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: i128 = depythonize(&u128::MIN.into_pyobject(py).unwrap()).unwrap();

            let _: i128 = depythonize(&i128::MAX.into_pyobject(py).unwrap()).unwrap();
            let _: i128 = depythonize(&i128::MIN.into_pyobject(py).unwrap()).unwrap();
        });
    }

    #[test]
    fn test_deserialize_bytes() {
        Python::attach(|py| {
            let obj = PyBytes::new(py, "hello".as_bytes());
            let actual: serde_bytes::ByteBuf = depythonize(&obj).unwrap();
            assert_eq!(actual, b"hello");
        })
    }

    #[test]
    fn test_deserialize_bytearray() {
        Python::attach(|py| {
            let obj = PyByteArray::new(py, "hello".as_bytes());
            let actual: serde_bytes::ByteBuf = depythonize(&obj).unwrap();
            assert_eq!(actual, b"hello");
        })
    }

    #[test]
    fn test_char() {
        let expected = 'a';
        let expected_json = json!("a");
        let code = c"'a'";
        test_de(code, &expected, &expected_json);
    }

    #[test]
    fn test_char_multibyte_codepoint() {
        // 'ä' is U+00E4: one Unicode codepoint, two UTF-8 bytes.
        // Previously, deserialize_char checked s.len() (byte length) != 1,
        // which incorrectly rejected any non-ASCII char. The fix checks
        // s.chars().count() (codepoint count) != 1 instead.
        Python::attach(|py| {
            let py_str = pyo3::types::PyString::new(py, "ä");
            let result = depythonize::<char>(py_str.as_any());
            assert_eq!(result.unwrap(), 'ä');
        });
    }

    #[test]
    fn test_unknown_type() {
        Python::attach(|py| {
            let obj = py
                .import("decimal")
                .unwrap()
                .getattr("Decimal")
                .unwrap()
                .call0()
                .unwrap();
            let err = depythonize::<serde_json::Value>(&obj).unwrap_err();
            assert!(matches!(
                *err.inner,
                ErrorImpl::UnsupportedType(name) if name == "Decimal"
            ));
        });
    }

    #[test]
    fn test_dataclass() {
        let code = c"\
from dataclasses import dataclass

@dataclass
class Point:
    x: int
    y: int

point = Point(1, 2)";

        #[derive(Debug, Deserialize, PartialEq)]
        struct Point {
            x: i32,
            y: i32,
        }

        let expected = Point { x: 1, y: 2 };
        let expected_json = json!({"x": 1, "y": 2});

        Python::attach(|py| {
            let locals = PyDict::new(py);
            py.run(code, None, Some(&locals)).unwrap();
            let obj = locals.get_item("point").unwrap().unwrap();
            test_de_with_obj(&obj, &expected, &expected_json);

            let map: HashMap<String, i32> = depythonize(&obj).unwrap();
            assert_eq!(map.len(), 2);
            assert_eq!(*map.get("x").unwrap(), 1);
            assert_eq!(*map.get("y").unwrap(), 2);
        });
    }

    #[test]
    fn test_dataclass_missing_field() {
        let code = c"\
from dataclasses import dataclass

@dataclass
class Point:
    x: int
    y: int

point = Point(1, 2)";

        #[derive(Debug, Deserialize, PartialEq)]
        struct Point {
            x: i32,
            y: i32,
            z: i32,
        }

        Python::attach(|py| {
            let locals = PyDict::new(py);
            py.run(code, None, Some(&locals)).unwrap();
            let obj = locals.get_item("point").unwrap().unwrap();
            let err = depythonize::<Point>(&obj).unwrap_err();
            assert!(matches!(
                *err.inner,
                ErrorImpl::Message(msg) if msg == "missing field `z`"
            ));
        });
    }

    #[test]
    fn test_dataclass_extra_field() {
        let code = c"\
from dataclasses import dataclass

@dataclass
class Point:
    x: int
    y: int
    z: int

point = Point(1, 2, 3)";

        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(deny_unknown_fields)]
        struct Point {
            x: i32,
            y: i32,
        }

        Python::attach(|py| {
            let locals = PyDict::new(py);
            py.run(code, None, Some(&locals)).unwrap();
            let obj = locals.get_item("point").unwrap().unwrap();
            let err = depythonize::<Point>(&obj).unwrap_err();
            assert!(matches!(
                *err.inner,
                ErrorImpl::Message(msg) if msg == "unknown field `z`, expected `x` or `y`"
            ));
        });
    }

    /// What the test visitor does with the elements or entries it is given.
    #[derive(Clone, Copy)]
    enum TestVisitor {
        /// Returns an error without reading anything.
        Fails,
        /// Reads one sequence element or one map entry, then stops.
        ReadsOne,
        /// Reads one map key, but not its value, then stops.
        ReadsKey,
    }

    impl<'de> de::Visitor<'de> for TestVisitor {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a sequence or map")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
            match self {
                TestVisitor::Fails => Err(de::Error::custom("visitor failed")),
                _ => seq.next_element::<de::IgnoredAny>().map(drop),
            }
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
            match self {
                TestVisitor::Fails => Err(de::Error::custom("visitor failed")),
                TestVisitor::ReadsOne => {
                    map.next_entry::<de::IgnoredAny, de::IgnoredAny>().map(drop)
                }
                TestVisitor::ReadsKey => map.next_key::<de::IgnoredAny>().map(drop),
            }
        }
    }

    /// Reads any single-variant enum, and hands its tuple or struct variant to the inner visitor.
    enum VariantVisitor {
        Tuple(TestVisitor),
        Struct(TestVisitor),
    }

    impl<'de> de::Visitor<'de> for VariantVisitor {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an enum")
        }

        fn visit_enum<A: de::EnumAccess<'de>>(self, data: A) -> std::result::Result<(), A::Error> {
            let (_, variant) = data.variant::<de::IgnoredAny>()?;
            match self {
                VariantVisitor::Tuple(visitor) => {
                    de::VariantAccess::tuple_variant(variant, 2, visitor)
                }
                VariantVisitor::Struct(visitor) => {
                    de::VariantAccess::struct_variant(variant, &[], visitor)
                }
            }
        }
    }

    /// A `Deserializer` method to drive the test visitor through.
    /// The tuple-like ones expect exactly two elements.
    type Entry = fn(&mut Depythonizer<'_, '_>, TestVisitor) -> Result<()>;

    fn any(d: &mut Depythonizer<'_, '_>, v: TestVisitor) -> Result<()> {
        de::Deserializer::deserialize_any(d, v)
    }
    fn seq(d: &mut Depythonizer<'_, '_>, v: TestVisitor) -> Result<()> {
        de::Deserializer::deserialize_seq(d, v)
    }
    fn tuple_struct(d: &mut Depythonizer<'_, '_>, v: TestVisitor) -> Result<()> {
        de::Deserializer::deserialize_tuple_struct(d, "T", 2, v)
    }
    fn map(d: &mut Depythonizer<'_, '_>, v: TestVisitor) -> Result<()> {
        de::Deserializer::deserialize_map(d, v)
    }
    fn tuple_variant(d: &mut Depythonizer<'_, '_>, v: TestVisitor) -> Result<()> {
        de::Deserializer::deserialize_enum(d, "E", &[], VariantVisitor::Tuple(v))
    }
    fn struct_variant(d: &mut Depythonizer<'_, '_>, v: TestVisitor) -> Result<()> {
        de::Deserializer::deserialize_enum(d, "E", &[], VariantVisitor::Struct(v))
    }

    /// Deserializes the Python expression `code` through `entry` with `visitor`.
    /// `code` can use the dataclasses `Point(x, y)` and `Single(x)`.
    fn run(code: &CStr, entry: Entry, visitor: TestVisitor) -> std::result::Result<(), String> {
        let classes = c"\
from dataclasses import dataclass

@dataclass
class Point:
    x: int
    y: int

@dataclass
class Single:
    x: int
";
        Python::attach(|py| {
            let locals = PyDict::new(py);
            py.run(classes, None, Some(&locals)).unwrap();
            let obj = py.eval(code, None, Some(&locals)).unwrap();
            entry(&mut Depythonizer::from_object(&obj), visitor).map_err(|e| e.to_string())
        })
    }

    #[test]
    fn test_leftover_sequence_elements_are_rejected() {
        use TestVisitor::ReadsOne;
        assert_eq!(run(c"[1]", seq, ReadsOne), Ok(()));
        assert_eq!(
            run(c"[1, 2]", seq, ReadsOne),
            Err("not all sequence elements were consumed".into())
        );
        assert_eq!(
            run(c"[1, 2]", any, ReadsOne),
            Err("not all sequence elements were consumed".into())
        );
        assert_eq!(
            run(c"[1, 2]", tuple_struct, ReadsOne),
            Err("not all sequence elements were consumed".into())
        );
        assert_eq!(
            run(c"{'E': [1, 2]}", tuple_variant, ReadsOne),
            Err("not all sequence elements were consumed".into())
        );
        assert_eq!(
            run(c"{1, 2}", seq, ReadsOne),
            Err("not all set elements were consumed".into())
        );
    }

    #[test]
    fn test_leftover_mapping_entries_are_rejected() {
        use TestVisitor::ReadsOne;
        assert_eq!(run(c"{'a': 1}", map, ReadsOne), Ok(()));
        assert_eq!(
            run(c"{'a': 1, 'b': 2}", map, ReadsOne),
            Err("not all mapping entries were consumed".into())
        );
        assert_eq!(
            run(c"{'a': 1, 'b': 2}", any, ReadsOne),
            Err("not all mapping entries were consumed".into())
        );
        assert_eq!(
            run(c"{'E': {'a': 1, 'b': 2}}", struct_variant, ReadsOne),
            Err("not all mapping entries were consumed".into())
        );
        assert_eq!(run(c"Single(1)", map, ReadsOne), Ok(()));
        assert_eq!(
            run(c"Point(1, 2)", map, ReadsOne),
            Err("not all dataclass fields were consumed".into())
        );
        assert_eq!(
            run(c"Point(1, 2)", any, ReadsOne),
            Err("not all dataclass fields were consumed".into())
        );
    }

    #[test]
    fn test_unread_mapping_values_are_rejected() {
        use TestVisitor::ReadsKey;
        assert_eq!(
            run(c"{'a': 1}", map, ReadsKey),
            Err("not all mapping entries were consumed".into())
        );
        assert_eq!(
            run(c"Single(1)", map, ReadsKey),
            Err("not all dataclass fields were consumed".into())
        );
    }

    #[test]
    fn test_visitor_errors_are_returned() {
        let cases: [(&CStr, Entry); 10] = [
            (c"[1, 2]", any),
            (c"{'a': 1}", any),
            (c"Single(1)", any),
            (c"[1, 2]", seq),
            (c"{1, 2}", seq),
            (c"[1, 2]", tuple_struct),
            (c"{'a': 1}", map),
            (c"Single(1)", map),
            (c"{'E': [1, 2]}", tuple_variant),
            (c"{'E': {'a': 1}}", struct_variant),
        ];
        for (code, entry) in cases {
            let result = run(code, entry, TestVisitor::Fails);
            assert_eq!(result, Err("visitor failed".into()), "{code:?}");
        }
    }

    #[test]
    fn test_set_modified_during_deserialization() {
        /// Reads one element, then grows the set it is iterating over.
        struct GrowSet<'a, 'py>(&'a Bound<'py, PySet>);

        impl<'de> de::Visitor<'de> for GrowSet<'_, '_> {
            type Value = ();

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a set")
            }

            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<(), A::Error> {
                seq.next_element::<de::IgnoredAny>()?;
                self.0.add(3).unwrap();
                Ok(())
            }
        }

        Python::attach(|py| {
            let set = PySet::new(py, [1, 2]).unwrap();
            let mut de = Depythonizer::from_object(set.as_any());
            let err = de::Deserializer::deserialize_seq(&mut de, GrowSet(&set)).unwrap_err();
            assert_eq!(
                err.to_string(),
                "RuntimeError: Set changed size during iteration"
            );
        });
    }

    #[test]
    fn test_dataclass_slots() {
        let code = c"\
from dataclasses import dataclass

@dataclass(slots=True)
class Point:
    x: int
    y: int

point = Point(1, 2)";

        #[derive(Debug, Deserialize, PartialEq)]
        struct Point {
            x: i32,
            y: i32,
        }

        let expected = Point { x: 1, y: 2 };
        let expected_json = json!({"x": 1, "y": 2});

        Python::attach(|py| {
            // `dataclass(slots=True)` requires Python 3.10
            if py.version_info() < (3, 10) {
                return;
            }

            let locals = PyDict::new(py);
            py.run(code, None, Some(&locals)).unwrap();
            let obj = locals.get_item("point").unwrap().unwrap();
            test_de_with_obj(&obj, &expected, &expected_json);

            let map: HashMap<String, i32> = depythonize(&obj).unwrap();
            assert_eq!(map.len(), 2);
            assert_eq!(*map.get("x").unwrap(), 1);
            assert_eq!(*map.get("y").unwrap(), 2);
        });
    }
}
