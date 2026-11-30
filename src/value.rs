//! VM-owned machine value model.
//!
//! Values are the execution boundary: requests marshal into them,
//! the engine computes over them, results marshal out of them.
//! Conversion to and from the upstream wire value is explicit here
//! so the engine core never imports compiler types.

use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct StorageKey {
    kind: u8,
    address: usize,
}

#[derive(Debug)]
struct StorageNode {
    references: u64,
    payload_cells: u64,
    children: Vec<StorageKey>,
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
            .collect::<Vec<_>>();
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
        for child in node.children {
            self.release_storage(child);
        }
    }
}

fn storage_key(value: &Value) -> Option<StorageKey> {
    match value {
        Value::Finite { payload, .. } => Some(StorageKey {
            kind: 0,
            address: Arc::as_ptr(payload) as usize,
        }),
        Value::Record { fields, .. } => Some(StorageKey {
            kind: 1,
            address: Arc::as_ptr(fields) as usize,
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

fn storage_shape(value: &Value) -> (Option<StorageKey>, u64, Vec<&Value>) {
    match value {
        Value::Finite { payload, .. } => (
            storage_key(value),
            payload.len() as u64,
            // The child values are stored in the payload vector.
            // The field names are metadata and are not VM value cells.
            payload.iter().map(|(_, child)| child).collect(),
        ),
        Value::Record { fields, .. } => (
            storage_key(value),
            fields.len() as u64,
            fields.iter().map(|(_, child)| child).collect(),
        ),
        Value::Sequence { elements } | Value::Vector { elements } => (
            storage_key(value),
            elements.len() as u64,
            elements.iter().collect(),
        ),
        Value::Mask { lanes } => (storage_key(value), lanes.len() as u64, Vec::new()),
        Value::Integer { .. } | Value::Boolean(_) | Value::Byte(_) | Value::FloatBits(_) => {
            (None, 0, Vec::new())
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
        let record = |value: Value| Value::Record {
            type_id: "test.record".to_owned(),
            name: "test.record".to_owned(),
            fields: Arc::new(vec![("items".to_owned(), value)]),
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
    Finite {
        type_id: String,
        variant_id: String,
        discriminant: u32,
        payload: Arc<Vec<(String, Value)>>,
    },
    Record {
        type_id: String,
        name: String,
        fields: Arc<Vec<(String, Value)>>,
    },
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
            Value::Finite { payload, .. } => {
                let mut total = 1u64;
                for (_, field) in payload.iter() {
                    total = total.saturating_add(field.cells_capped(cap));
                    if total >= cap {
                        return cap;
                    }
                }
                total
            }
            Value::Record { fields, .. } => {
                let mut total = 1u64;
                for (_, field) in fields.iter() {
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
            Value::Finite { .. } => "finite",
            Value::Record { .. } => "record",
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
        } => Value::Finite {
            type_id: type_identity.0.clone(),
            variant_id: variant_identity.0.clone(),
            discriminant: *discriminant,
            payload: Arc::new(
                payload
                    .iter()
                    .map(|(name, item)| (name.clone(), from_wire(item)))
                    .collect(),
            ),
        },
        W::Record {
            type_identity,
            name,
            fields,
        } => Value::Record {
            type_id: type_identity.0.clone(),
            name: name.clone(),
            fields: Arc::new(
                fields
                    .iter()
                    .map(|(name, item)| (name.clone(), from_wire(item)))
                    .collect(),
            ),
        },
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
        Value::Finite {
            type_id,
            variant_id,
            discriminant,
            payload,
        } => W::Finite {
            type_identity: SemanticId(type_id.clone()),
            variant_identity: SemanticId(variant_id.clone()),
            discriminant: *discriminant,
            payload: Arc::new(
                payload
                    .iter()
                    .map(|(name, item)| (name.clone(), to_wire(item)))
                    .collect(),
            ),
        },
        Value::Record {
            type_id,
            name,
            fields,
        } => W::Record {
            type_identity: SemanticId(type_id.clone()),
            name: name.clone(),
            fields: Arc::new(
                fields
                    .iter()
                    .map(|(name, item)| (name.clone(), to_wire(item)))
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
