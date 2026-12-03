//! VM-owned machine value model.
//!
//! Values are the execution boundary: requests marshal into them,
//! the engine computes over them, results marshal out of them.
//! Conversion to and from the upstream wire value is explicit here
//! so the engine core never imports compiler types.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordShape {
    pub type_id: Arc<str>,
    pub name: Arc<str>,
    pub field_names: Box<[Arc<str>]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordStorage {
    pub shape: Arc<RecordShape>,
    pub values: Box<[Value]>,
}

impl RecordStorage {
    pub fn type_id(&self) -> &str {
        &self.shape.type_id
    }

    pub fn name(&self) -> &str {
        &self.shape.name
    }

    pub fn field(&self, name: &str) -> Option<&Value> {
        self.shape
            .field_names
            .iter()
            .position(|candidate| candidate.as_ref() == name)
            .and_then(|idx| self.values.get(idx))
    }

    pub fn fields(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.shape
            .field_names
            .iter()
            .map(Arc::as_ref)
            .zip(self.values.iter())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FiniteShape {
    pub type_id: Arc<str>,
    pub variant_id: Arc<str>,
    pub discriminant: u32,
    pub field_names: Box<[Arc<str>]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FiniteStorage {
    pub shape: Arc<FiniteShape>,
    pub values: Box<[Value]>,
}

impl FiniteStorage {
    pub fn type_id(&self) -> &str {
        &self.shape.type_id
    }

    pub fn variant_id(&self) -> &str {
        &self.shape.variant_id
    }

    pub fn discriminant(&self) -> u32 {
        self.shape.discriminant
    }

    pub fn field(&self, name: &str) -> Option<&Value> {
        self.shape
            .field_names
            .iter()
            .position(|candidate| candidate.as_ref() == name)
            .and_then(|idx| self.values.get(idx))
    }

    pub fn payload(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.shape
            .field_names
            .iter()
            .map(Arc::as_ref)
            .zip(self.values.iter())
    }
}

#[derive(Default)]
struct ShapeInterner {
    strings: HashMap<Box<str>, Arc<str>>,
    records: HashMap<RecordShape, Arc<RecordShape>>,
    finites: HashMap<FiniteShape, Arc<FiniteShape>>,
}

impl ShapeInterner {
    fn intern_str(&mut self, text: &str) -> Arc<str> {
        if let Some(existing) = self.strings.get(text) {
            return Arc::clone(existing);
        }
        let arc: Arc<str> = Arc::from(text);
        self.strings.insert(Box::from(text), Arc::clone(&arc));
        arc
    }

    fn intern_record(
        &mut self,
        type_id: &str,
        name: &str,
        field_names: impl Iterator<Item = impl AsRef<str>>,
    ) -> Arc<RecordShape> {
        let key = RecordShape {
            type_id: self.intern_str(type_id),
            name: self.intern_str(name),
            field_names: field_names
                .map(|field| self.intern_str(field.as_ref()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        };
        if let Some(existing) = self.records.get(&key) {
            return Arc::clone(existing);
        }
        let arc = Arc::new(key.clone());
        self.records.insert(key, Arc::clone(&arc));
        arc
    }

    fn intern_finite(
        &mut self,
        type_id: &str,
        variant_id: &str,
        discriminant: u32,
        field_names: impl Iterator<Item = impl AsRef<str>>,
    ) -> Arc<FiniteShape> {
        let key = FiniteShape {
            type_id: self.intern_str(type_id),
            variant_id: self.intern_str(variant_id),
            discriminant,
            field_names: field_names
                .map(|field| self.intern_str(field.as_ref()))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        };
        if let Some(existing) = self.finites.get(&key) {
            return Arc::clone(existing);
        }
        let arc = Arc::new(key.clone());
        self.finites.insert(key, Arc::clone(&arc));
        arc
    }
}

thread_local! {
    static SHAPE_INTERNER: RefCell<ShapeInterner> = RefCell::new(ShapeInterner::default());
}

impl serde::Serialize for RecordStorage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        struct FieldsSeq<'a>(&'a RecordStorage);
        impl serde::Serialize for FieldsSeq<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeSeq;
                let mut seq = serializer.serialize_seq(Some(self.0.values.len()))?;
                for (name, value) in self.0.fields() {
                    seq.serialize_element(&(name, value))?;
                }
                seq.end()
            }
        }
        let mut state = serializer.serialize_struct("Record", 3)?;
        state.serialize_field("type_id", self.type_id())?;
        state.serialize_field("name", self.name())?;
        state.serialize_field("fields", &FieldsSeq(self))?;
        state.end()
    }
}

impl<'de> serde::Deserialize<'de> for RecordStorage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct RawRecord {
            type_id: String,
            name: String,
            fields: Vec<(String, Value)>,
        }
        let raw = RawRecord::deserialize(deserializer)?;
        let shape = SHAPE_INTERNER.with(|interner| {
            interner.borrow_mut().intern_record(
                &raw.type_id,
                &raw.name,
                raw.fields.iter().map(|(k, _)| k.as_str()),
            )
        });
        let values = raw
            .fields
            .into_iter()
            .map(|(_, v)| v)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(RecordStorage { shape, values })
    }
}

impl serde::Serialize for FiniteStorage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        struct PayloadSeq<'a>(&'a FiniteStorage);
        impl serde::Serialize for PayloadSeq<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeSeq;
                let mut seq = serializer.serialize_seq(Some(self.0.values.len()))?;
                for (name, value) in self.0.payload() {
                    seq.serialize_element(&(name, value))?;
                }
                seq.end()
            }
        }
        let mut state = serializer.serialize_struct("Finite", 4)?;
        state.serialize_field("type_id", self.type_id())?;
        state.serialize_field("variant_id", self.variant_id())?;
        state.serialize_field("discriminant", &self.discriminant())?;
        state.serialize_field("payload", &PayloadSeq(self))?;
        state.end()
    }
}

impl<'de> serde::Deserialize<'de> for FiniteStorage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct RawFinite {
            type_id: String,
            variant_id: String,
            discriminant: u32,
            payload: Vec<(String, Value)>,
        }
        let raw = RawFinite::deserialize(deserializer)?;
        let shape = SHAPE_INTERNER.with(|interner| {
            interner.borrow_mut().intern_finite(
                &raw.type_id,
                &raw.variant_id,
                raw.discriminant,
                raw.payload.iter().map(|(k, _)| k.as_str()),
            )
        });
        let values = raw
            .payload
            .into_iter()
            .map(|(_, v)| v)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(FiniteStorage { shape, values })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct StorageKey {
    kind: u8,
    address: usize,
}

#[derive(Debug)]
struct StorageNode {
    references: u64,
    payload_cells: u64,
    children: Box<[StorageKey]>,
}

/// Counts roots per binding while counting each live Arc-backed payload
/// once. Edges inside a shared payload are registered only while that
/// payload is live, so aliases and projections do not multiply recursive
/// cell charges.
#[derive(Debug, Default)]
pub(crate) struct ValueCellAccounting {
    cells: u64,
    storage: HashMap<StorageKey, StorageNode>,
}

impl ValueCellAccounting {
    pub(crate) fn cells(&self) -> u64 {
        self.cells
    }

    pub(crate) fn acquire(&mut self, value: &Value) -> u64 {
        let before = self.cells;
        self.cells = self.cells.saturating_add(1);
        self.acquire_storage_for(value);
        self.cells.saturating_sub(before)
    }

    pub(crate) fn release(&mut self, value: &Value) -> u64 {
        let before = self.cells;
        self.cells = self.cells.saturating_sub(1);
        if let Some(key) = storage_key(value) {
            self.release_storage(key);
        }
        before.saturating_sub(self.cells)
    }

    fn acquire_storage_for(&mut self, value: &Value) {
        let (Some(key), payload_cells, children) = storage_shape(value) else {
            return;
        };
        if let Some(node) = self.storage.get_mut(&key) {
            node.references = node.references.saturating_add(1);
            return;
        }

        let child_keys = children
            .iter()
            .filter_map(|child| storage_key(child))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        self.storage.insert(
            key,
            StorageNode {
                references: 1,
                payload_cells,
                children: child_keys,
            },
        );
        self.cells = self.cells.saturating_add(payload_cells);
        for child in children {
            self.acquire_storage_for(child);
        }
    }

    fn release_storage(&mut self, key: StorageKey) {
        let Some(node) = self.storage.get_mut(&key) else {
            return;
        };
        if node.references > 1 {
            node.references -= 1;
            return;
        }
        let node = self.storage.remove(&key).expect("storage node exists");
        self.cells = self.cells.saturating_sub(node.payload_cells);
        for child in node.children.iter().copied() {
            self.release_storage(child);
        }
    }
}

fn storage_key(value: &Value) -> Option<StorageKey> {
    match value {
        Value::Finite(storage) => Some(StorageKey {
            kind: 0,
            address: Arc::as_ptr(storage) as usize,
        }),
        Value::Record(storage) => Some(StorageKey {
            kind: 1,
            address: Arc::as_ptr(storage) as usize,
        }),
        Value::Sequence { elements } => Some(StorageKey {
            kind: 2,
            address: Arc::as_ptr(elements) as usize,
        }),
        Value::Vector { elements } => Some(StorageKey {
            kind: 3,
            address: Arc::as_ptr(elements) as usize,
        }),
        Value::Mask { lanes } => Some(StorageKey {
            kind: 4,
            address: Arc::as_ptr(lanes) as usize,
        }),
        Value::Integer { .. } | Value::Boolean(_) | Value::Byte(_) | Value::FloatBits(_) => None,
    }
}

fn storage_shape(value: &Value) -> (Option<StorageKey>, u64, &[Value]) {
    match value {
        Value::Finite(storage) => (
            storage_key(value),
            storage.values.len() as u64,
            &storage.values,
        ),
        Value::Record(storage) => (
            storage_key(value),
            storage.values.len() as u64,
            &storage.values,
        ),
        Value::Sequence { elements } | Value::Vector { elements } => {
            (storage_key(value), elements.len() as u64, elements)
        }
        Value::Mask { lanes } => (storage_key(value), lanes.len() as u64, &[]),
        Value::Integer { .. } | Value::Boolean(_) | Value::Byte(_) | Value::FloatBits(_) => {
            (None, 0, &[])
        }
    }
}

#[cfg(test)]
mod accounting_tests {
    use super::{Value, ValueCellAccounting};
    use std::sync::Arc;

    fn integer(value: i128) -> Value {
        Value::Integer {
            value,
            bits: 64,
            signed: true,
        }
    }

    fn sequence(values: Vec<Value>) -> Value {
        Value::Sequence {
            elements: Arc::new(values),
        }
    }

    #[test]
    fn shared_aggregate_payload_is_charged_once_until_last_reference() {
        let first = sequence(vec![integer(1), integer(2)]);
        let second = first.clone();
        let mut accounting = ValueCellAccounting::default();

        assert_eq!(accounting.acquire(&first), 3);
        assert_eq!(accounting.acquire(&second), 1);
        assert_eq!(accounting.cells(), 4);
        assert_eq!(accounting.release(&first), 1);
        assert_eq!(accounting.cells(), 3);
        assert_eq!(accounting.release(&second), 3);
        assert_eq!(accounting.cells(), 0);
    }

    #[test]
    fn equal_but_independent_aggregates_keep_separate_payload_charges() {
        let first = sequence(vec![integer(1), integer(2)]);
        let second = sequence(vec![integer(1), integer(2)]);
        let mut accounting = ValueCellAccounting::default();

        assert_eq!(accounting.acquire(&first), 3);
        assert_eq!(accounting.acquire(&second), 3);
        assert_eq!(accounting.cells(), 6);
        assert_eq!(accounting.release(&first), 3);
        assert_eq!(accounting.release(&second), 3);
        assert_eq!(accounting.cells(), 0);
    }

    #[test]
    fn nested_shared_storage_is_released_after_its_last_parent() {
        let shared = sequence(vec![integer(1), integer(2)]);
        let record = |value: Value| {
            Value::record(
                "test.record",
                "test.record",
                vec![("items", value)],
            )
        };
        let first = record(shared.clone());
        let second = record(shared);
        let mut accounting = ValueCellAccounting::default();

        assert_eq!(accounting.acquire(&first), 4);
        assert_eq!(accounting.acquire(&second), 2);
        assert_eq!(accounting.cells(), 6);
        assert_eq!(accounting.release(&first), 2);
        assert_eq!(accounting.cells(), 4);
        assert_eq!(accounting.release(&second), 4);
        assert_eq!(accounting.cells(), 0);
    }

    #[test]
    fn compact_value_shares_interned_shapes_and_preserves_batch_json() {
        assert!(
            std::mem::size_of::<Value>() <= 32,
            "Value grew to {} bytes",
            std::mem::size_of::<Value>()
        );
        let rec1 = Value::record(
            "mncs:0.2:record-type:mncs.test.v1::Item::a%3Au64%3Bb%3Abool",
            "Item",
            vec![("a", integer(7)), ("b", Value::Boolean(true))],
        );
        let rec2 = Value::record(
            "mncs:0.2:record-type:mncs.test.v1::Item::a%3Au64%3Bb%3Abool",
            "Item",
            vec![("a", integer(9)), ("b", Value::Boolean(false))],
        );
        let (Value::Record(s1), Value::Record(s2)) = (&rec1, &rec2) else {
            panic!("expected records");
        };
        assert!(Arc::ptr_eq(&s1.shape, &s2.shape));
        assert!(!Arc::ptr_eq(s1, s2));

        let fin1 = Value::finite(
            "mncs:0.2:finite-type:mncs.test.v1::List",
            "mncs:0.2:finite-variant:mncs.test.v1::List::Cons",
            1,
            vec![("head", rec1.clone()), ("tail", Value::Boolean(false))],
        );
        let fin2 = Value::finite(
            "mncs:0.2:finite-type:mncs.test.v1::List",
            "mncs:0.2:finite-variant:mncs.test.v1::List::Cons",
            1,
            vec![("head", rec2.clone()), ("tail", fin1.clone())],
        );
        let (Value::Finite(f1), Value::Finite(f2)) = (&fin1, &fin2) else {
            panic!("expected finites");
        };
        assert!(Arc::ptr_eq(&f1.shape, &f2.shape));

        // Verify exact batch JSON serialization format matches prior Value layout.
        let json = serde_json::to_string(&rec1).expect("serialize record");
        assert_eq!(
            json,
            r#"{"Record":{"type_id":"mncs:0.2:record-type:mncs.test.v1::Item::a%3Au64%3Bb%3Abool","name":"Item","fields":[["a",{"Integer":{"value":7,"bits":64,"signed":true}}],["b",{"Boolean":true}]]}}"#
        );
        let roundtrip: Value = serde_json::from_str(&json).expect("deserialize record");
        assert_eq!(roundtrip, rec1);

        let fin_json = serde_json::to_string(&fin1).expect("serialize finite");
        assert!(fin_json.starts_with(r#"{"Finite":{"type_id":"mncs:0.2:finite-type:mncs.test.v1::List","variant_id":"mncs:0.2:finite-variant:mncs.test.v1::List::Cons","discriminant":1,"payload":[["head","#));
        let fin_roundtrip: Value = serde_json::from_str(&fin_json).expect("deserialize finite");
        assert_eq!(fin_roundtrip, fin1);
    }
}

/// One runtime value. Logical, not physical: no layout, offset, or
/// host address participates in meaning.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Value {
    Integer {
        value: i128,
        bits: u32,
        signed: bool,
    },
    Boolean(bool),
    Byte(u8),
    /// IEEE-754 binary64 bits. Language-owned scalar kernels define
    /// arithmetic and conversion semantics over this representation.
    FloatBits(u64),
    Finite(Arc<FiniteStorage>),
    Record(Arc<RecordStorage>),
    Sequence {
        elements: Arc<Vec<Value>>,
    },
    Vector {
        elements: Arc<Vec<Value>>,
    },
    Mask {
        lanes: Arc<Vec<bool>>,
    },
}

impl Value {
    /// Construct a compact `Value::Record` sharing an interned [`RecordShape`].
    pub fn record<S: AsRef<str>>(
        type_id: &str,
        name: &str,
        fields: Vec<(S, Value)>,
    ) -> Self {
        let shape = SHAPE_INTERNER.with(|interner| {
            interner.borrow_mut().intern_record(
                type_id,
                name,
                fields.iter().map(|(field, _)| field.as_ref()),
            )
        });
        let values = fields
            .into_iter()
            .map(|(_, value)| value)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Value::Record(Arc::new(RecordStorage { shape, values }))
    }

    /// Construct a compact `Value::Finite` sharing an interned [`FiniteShape`].
    pub fn finite<S: AsRef<str>>(
        type_id: &str,
        variant_id: &str,
        discriminant: u32,
        payload: Vec<(S, Value)>,
    ) -> Self {
        let shape = SHAPE_INTERNER.with(|interner| {
            interner.borrow_mut().intern_finite(
                type_id,
                variant_id,
                discriminant,
                payload.iter().map(|(field, _)| field.as_ref()),
            )
        });
        let values = payload
            .into_iter()
            .map(|(_, value)| value)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Value::Finite(Arc::new(FiniteStorage { shape, values }))
    }

    /// Conservative recursive size of this value in isolation.
    /// Containers count their elements recursively with a hard cap.
    /// Engine memory budgets use [`ValueCellAccounting`] so shared
    /// aggregate payloads are counted once across live bindings.
    pub fn cells(&self) -> u64 {
        self.cells_capped(1_000_000)
    }

    fn cells_capped(&self, cap: u64) -> u64 {
        match self {
            Value::Integer { .. } | Value::Boolean(_) | Value::Byte(_) | Value::FloatBits(_) => 1,
            Value::Finite(storage) => {
                let mut total = 1u64;
                for field in storage.values.iter() {
                    total = total.saturating_add(field.cells_capped(cap));
                    if total >= cap {
                        return cap;
                    }
                }
                total
            }
            Value::Record(storage) => {
                let mut total = 1u64;
                for field in storage.values.iter() {
                    total = total.saturating_add(field.cells_capped(cap));
                    if total >= cap {
                        return cap;
                    }
                }
                total
            }
            Value::Sequence { elements } | Value::Vector { elements } => {
                let mut total = 1u64;
                for element in elements.iter() {
                    total = total.saturating_add(element.cells_capped(cap));
                    if total >= cap {
                        return cap;
                    }
                }
                total
            }
            Value::Mask { lanes } => 1u64.saturating_add(lanes.len() as u64),
        }
    }

    /// Short kind tag for evidence and diagnostics.
    pub fn kind_tag(&self) -> &'static str {
        match self {
            Value::Integer { .. } => "integer",
            Value::Boolean(_) => "boolean",
            Value::Byte(_) => "byte",
            Value::FloatBits(_) => "float",
            Value::Finite(_) => "finite",
            Value::Record(_) => "record",
            Value::Sequence { .. } => "sequence",
            Value::Vector { .. } => "vector",
            Value::Mask { .. } => "mask",
        }
    }
}

/// Marshal an upstream wire value into the VM model.
pub fn from_wire(value: &mncs_model::ExecutionValue) -> Value {
    use mncs_model::ExecutionValue as W;
    match value {
        W::Integer { value, ty } => Value::Integer {
            value: *value,
            bits: u32::from(ty.bits),
            signed: ty.signed,
        },
        W::Boolean { value } => Value::Boolean(*value),
        W::Byte { value } => Value::Byte((*value).clamp(0, 255) as u8),
        W::Float { bits, .. } => Value::FloatBits(*bits),
        W::Finite {
            type_identity,
            variant_identity,
            discriminant,
            payload,
        } => Value::finite(
            &type_identity.0,
            &variant_identity.0,
            *discriminant,
            payload
                .iter()
                .map(|(name, item)| (name.as_str(), from_wire(item)))
                .collect(),
        ),
        W::Record {
            type_identity,
            name,
            fields,
        } => Value::record(
            &type_identity.0,
            name,
            fields
                .iter()
                .map(|(name, item)| (name.as_str(), from_wire(item)))
                .collect(),
        ),
        W::Sequence { values } => Value::Sequence {
            elements: Arc::new(values.iter().map(from_wire).collect()),
        },
        W::Vector { values } => Value::Vector {
            elements: Arc::new(values.iter().map(from_wire).collect()),
        },
        W::Mask { lanes } => Value::Mask {
            lanes: lanes.clone(),
        },
    }
}

/// Marshal a VM value back to the upstream wire value for results,
/// evidence, and differential comparison.
pub fn to_wire(value: &Value) -> mncs_model::ExecutionValue {
    use mncs_model::{ExecutionValue as W, IntegerType, SemanticId};
    match value {
        Value::Integer {
            value,
            bits,
            signed,
        } => W::Integer {
            value: *value,
            ty: IntegerType {
                bits: (*bits).min(126) as u16,
                signed: *signed,
            },
        },
        Value::Boolean(value) => W::Boolean { value: *value },
        Value::Byte(value) => W::Byte {
            value: i128::from(*value),
        },
        Value::FloatBits(bits) => W::Float {
            bits: *bits,
            ty: mncs_model::FloatType::f64(),
        },
        Value::Finite(storage) => W::Finite {
            type_identity: SemanticId(storage.type_id().to_owned()),
            variant_identity: SemanticId(storage.variant_id().to_owned()),
            discriminant: storage.discriminant(),
            payload: Arc::new(
                storage
                    .payload()
                    .map(|(name, item)| (name.to_owned(), to_wire(item)))
                    .collect(),
            ),
        },
        Value::Record(storage) => W::Record {
            type_identity: SemanticId(storage.type_id().to_owned()),
            name: storage.name().to_owned(),
            fields: Arc::new(
                storage
                    .fields()
                    .map(|(name, item)| (name.to_owned(), to_wire(item)))
                    .collect(),
            ),
        },
        Value::Sequence { elements } => W::Sequence {
            values: Arc::new(elements.iter().map(to_wire).collect()),
        },
        Value::Vector { elements } => W::Vector {
            values: Arc::new(elements.iter().map(to_wire).collect()),
        },
        Value::Mask { lanes } => W::Mask {
            lanes: lanes.clone(),
        },
    }
}
