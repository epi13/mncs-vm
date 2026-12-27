//! VM-owned machine value model.
//!
//! Values are the execution boundary: requests marshal into them,
//! the engine computes over them, results marshal out of them.
//! Conversion to and from the upstream wire value is explicit here
//! so the engine core never imports compiler types.

use std::cell::RefCell;
use std::collections::hash_map::Entry;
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

    #[inline]
    pub fn field_arc(&self, name: &Arc<str>) -> Option<&Value> {
        self.shape
            .field_names
            .iter()
            .position(|candidate| {
                Arc::ptr_eq(candidate, name) || candidate.as_ref() == name.as_ref()
            })
            .and_then(|idx| self.values.get(idx))
    }

    #[inline]
    pub fn field_arc_hint(&self, hint: usize, name: &Arc<str>) -> Option<&Value> {
        if let Some(candidate) = self.shape.field_names.get(hint) {
            if Arc::ptr_eq(candidate, name) || candidate.as_ref() == name.as_ref() {
                return self.values.get(hint);
            }
        }
        self.field_arc(name)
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

    #[inline]
    pub fn field_arc(&self, name: &Arc<str>) -> Option<&Value> {
        self.shape
            .field_names
            .iter()
            .position(|candidate| {
                Arc::ptr_eq(candidate, name) || candidate.as_ref() == name.as_ref()
            })
            .and_then(|idx| self.values.get(idx))
    }

    #[inline]
    pub fn field_arc_hint(&self, hint: usize, name: &Arc<str>) -> Option<&Value> {
        if let Some(candidate) = self.shape.field_names.get(hint) {
            if Arc::ptr_eq(candidate, name) || candidate.as_ref() == name.as_ref() {
                return self.values.get(hint);
            }
        }
        self.field_arc(name)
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

pub(crate) fn intern_str(text: &str) -> Arc<str> {
    SHAPE_INTERNER.with(|interner| interner.borrow_mut().intern_str(text))
}

pub(crate) fn intern_record_shape(
    type_id: &str,
    name: &str,
    field_names: &[&str],
) -> Arc<RecordShape> {
    SHAPE_INTERNER.with(|interner| {
        interner
            .borrow_mut()
            .intern_record(type_id, name, field_names.iter().copied())
    })
}

pub(crate) fn intern_finite_shape(
    type_id: &str,
    variant_id: &str,
    discriminant: u32,
    field_names: &[&str],
) -> Arc<FiniteShape> {
    SHAPE_INTERNER.with(|interner| {
        interner.borrow_mut().intern_finite(
            type_id,
            variant_id,
            discriminant,
            field_names.iter().copied(),
        )
    })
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
pub(crate) struct StorageKey {
    kind: u8,
    address: usize,
}

#[derive(Default)]
struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517cc1b727220a95);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x517cc1b727220a95);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct FxBuildHasher;

impl std::hash::BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;
    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher(0)
    }
}

#[inline]
pub(crate) fn is_scalar_value(value: &Value) -> bool {
    matches!(
        value,
        Value::Integer { .. } | Value::Boolean(_) | Value::Byte(_) | Value::FloatBits(_)
    )
}

/// Counts roots per binding while counting each live Arc-backed payload
/// once. Edges inside a shared payload are registered only while that
/// payload is live, so aliases and projections do not multiply recursive
/// cell charges.
#[derive(Debug, Default)]
pub(crate) struct ValueCellAccounting {
    cells: u64,
    storage: HashMap<StorageKey, u64, FxBuildHasher>,
}

impl ValueCellAccounting {
    #[inline]
    pub(crate) fn cells(&self) -> u64 {
        self.cells
    }

    pub(crate) fn storage_node_count(&self) -> usize {
        self.storage.len()
    }

    pub(crate) fn references_of(&self, key: StorageKey) -> u64 {
        self.storage.get(&key).copied().unwrap_or(0)
    }

    #[inline]
    pub(crate) fn acquire(&mut self, value: &Value) -> u64 {
        if is_scalar_value(value) {
            self.cells = self.cells.saturating_add(1);
            return 1;
        }
        let before = self.cells;
        self.cells = self.cells.saturating_add(1);
        self.acquire_storage_for(value);
        self.cells.saturating_sub(before)
    }

    #[inline]
    pub(crate) fn release(&mut self, value: &Value) -> u64 {
        if is_scalar_value(value) {
            self.cells = self.cells.saturating_sub(1);
            return 1;
        }
        let before = self.cells;
        self.cells = self.cells.saturating_sub(1);
        self.release_storage_for(value);
        before.saturating_sub(self.cells)
    }

    #[inline]
    pub(crate) fn replace_scalar(&mut self, old: Option<&Value>) {
        if let Some(prev) = old {
            if is_scalar_value(prev) {
                return;
            }
            self.cells = self.cells.saturating_add(1);
            self.release(prev);
        } else {
            self.cells = self.cells.saturating_add(1);
        }
    }

    #[inline]
    pub(crate) fn replace(&mut self, old: Option<&Value>, new: &Value) {
        if is_scalar_value(new) {
            if let Some(prev) = old {
                if is_scalar_value(prev) {
                    return;
                }
                self.cells = self.cells.saturating_add(1);
                self.release(prev);
                return;
            }
            self.cells = self.cells.saturating_add(1);
            return;
        }
        self.acquire(new);
        if let Some(prev) = old {
            self.release(prev);
        }
    }

    fn acquire_storage_for(&mut self, value: &Value) {
        let (Some(key), payload_cells, children) = storage_shape(value) else {
            return;
        };
        match self.storage.entry(key) {
            Entry::Occupied(mut entry) => {
                *entry.get_mut() = entry.get().saturating_add(1);
                return;
            }
            Entry::Vacant(entry) => {
                entry.insert(1);
            }
        }
        self.cells = self.cells.saturating_add(payload_cells);
        for child in children {
            if !is_scalar_value(child) {
                self.acquire_storage_for(child);
            }
        }
    }

    fn release_storage_for(&mut self, value: &Value) {
        let (Some(key), payload_cells, children) = storage_shape(value) else {
            return;
        };
        match self.storage.entry(key) {
            Entry::Occupied(mut entry) => {
                let refs = *entry.get();
                if refs > 1 {
                    *entry.get_mut() = refs - 1;
                    return;
                }
                entry.remove();
            }
            Entry::Vacant(_) => return,
        }
        self.cells = self.cells.saturating_sub(payload_cells);
        for child in children {
            if !is_scalar_value(child) {
                self.release_storage_for(child);
            }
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

pub(crate) fn value_type_label(value: &Value) -> String {
    match value {
        Value::Record(storage) => format!("record:{} ({})", storage.name(), storage.type_id()),
        Value::Finite(storage) => {
            format!("finite:{} ({})", storage.variant_id(), storage.type_id())
        }
        Value::Sequence { .. } => "sequence".to_owned(),
        Value::Vector { .. } => "vector".to_owned(),
        Value::Mask { .. } => "mask".to_owned(),
        Value::Integer { .. } => "integer".to_owned(),
        Value::Boolean(_) => "boolean".to_owned(),
        Value::Byte(_) => "byte".to_owned(),
        Value::FloatBits(_) => "float".to_owned(),
    }
}

pub(crate) fn value_top_len(value: &Value) -> usize {
    match value {
        Value::Record(storage) => storage.values.len(),
        Value::Finite(storage) => storage.values.len(),
        Value::Sequence { elements } | Value::Vector { elements } => elements.len(),
        Value::Mask { lanes } => lanes.len(),
        _ => 0,
    }
}

/// Perform an independent, iterative reachable-value traversal over all live
/// frame bindings and compare against the incremental [`ValueCellAccounting`]
/// ledger. Returns a bounded JSON report attributing live cells by storage
/// type, call stack frame, and largest retained bindings.
pub(crate) fn analyze_live_frames(
    frames: &[(
        usize,
        String,
        String,
        usize,
        &std::collections::BTreeMap<String, Value>,
    )],
    ledger: &ValueCellAccounting,
) -> serde_json::Value {
    use std::collections::HashSet;

    let mut global_seen: HashSet<StorageKey> = HashSet::new();
    let mut reachable_root_bindings: u64 = 0;
    let mut reachable_payload_cells: u64 = 0;
    let mut shared_storage_nodes: u64 = 0;
    let mut shared_payload_cells: u64 = 0;
    // type_label -> (node_count, payload_cells, shared_node_count)
    let mut by_type: HashMap<String, (u64, u64, u64)> = HashMap::new();

    // Pass 1: global iterative DFS across all live frame roots.
    let mut worklist: Vec<&Value> = Vec::new();
    for (_, _, _, _, values) in frames {
        reachable_root_bindings += values.len() as u64;
        for value in values.values() {
            worklist.push(value);
        }
    }
    while let Some(val) = worklist.pop() {
        let (Some(key), payload_cells, children) = storage_shape(val) else {
            continue;
        };
        if !global_seen.insert(key) {
            continue;
        }
        reachable_payload_cells = reachable_payload_cells.saturating_add(payload_cells);
        let is_shared = ledger.references_of(key) > 1;
        if is_shared {
            shared_storage_nodes += 1;
            shared_payload_cells = shared_payload_cells.saturating_add(payload_cells);
        }
        let label = value_type_label(val);
        let entry = by_type.entry(label).or_insert((0, 0, 0));
        entry.0 += 1;
        entry.1 = entry.1.saturating_add(payload_cells);
        if is_shared {
            entry.2 += 1;
        }
        for child in children {
            if storage_key(child).is_some() {
                worklist.push(child);
            }
        }
    }

    let reachable_unique_cells = reachable_root_bindings.saturating_add(reachable_payload_cells);
    let ledger_cells = ledger.cells();

    // Pass 2: measure distinct aggregate root bindings (deduplicated by StorageKey).
    let mut root_cache: HashMap<StorageKey, (u64, u64, u64)> = HashMap::new();
    let mut measure_root = |val: &Value| -> (u64, u64, u64) {
        let Some(root_key) = storage_key(val) else {
            return (1, 0, 0);
        };
        if let Some(&cached) = root_cache.get(&root_key) {
            return cached;
        }
        let mut seen: HashSet<StorageKey> = HashSet::new();
        let mut stack = vec![val];
        let mut total_cells: u64 = 1;
        let mut shared_cells: u64 = 0;
        let mut node_count: u64 = 0;
        while let Some(cur) = stack.pop() {
            let (Some(k), payload_cells, children) = storage_shape(cur) else {
                continue;
            };
            if !seen.insert(k) {
                continue;
            }
            node_count += 1;
            total_cells = total_cells.saturating_add(payload_cells);
            if ledger.references_of(k) > 1 {
                shared_cells = shared_cells.saturating_add(payload_cells);
            }
            for child in children {
                if storage_key(child).is_some() {
                    stack.push(child);
                }
            }
        }
        let result = (total_cells, shared_cells, node_count);
        root_cache.insert(root_key, result);
        result
    };

    let mut binding_rows: Vec<(u64, serde_json::Value)> = Vec::new();
    let mut frame_rows: Vec<serde_json::Value> = Vec::new();
    for (depth, function, block, ip, values) in frames {
        let mut frame_max_binding_cells: u64 = 0;
        let mut frame_aggregate_bindings: usize = 0;
        for (binding, val) in values.iter() {
            if storage_key(val).is_some() {
                frame_aggregate_bindings += 1;
                let (unique_cells, shared_cells, node_count) = measure_root(val);
                frame_max_binding_cells = frame_max_binding_cells.max(unique_cells);
                binding_rows.push((
                    unique_cells,
                    serde_json::json!({
                        "frame_depth": depth,
                        "function": function,
                        "block": block,
                        "binding": binding,
                        "kind": val.kind_tag(),
                        "type_label": value_type_label(val),
                        "top_level_len": value_top_len(val),
                        "unique_cells": unique_cells,
                        "shared_cells": shared_cells,
                        "exclusive_cells": unique_cells.saturating_sub(shared_cells),
                        "storage_nodes": node_count,
                        "root_refcount": storage_key(val).map_or(0, |k| ledger.references_of(k)),
                    }),
                ));
            }
        }
        frame_rows.push(serde_json::json!({
            "depth": depth,
            "function": function,
            "block": block,
            "ip": ip,
            "live_bindings": values.len(),
            "aggregate_bindings": frame_aggregate_bindings,
            "largest_binding_cells": frame_max_binding_cells,
        }));
    }

    binding_rows.sort_by(|a, b| b.0.cmp(&a.0));
    let top_bindings: Vec<serde_json::Value> = binding_rows
        .into_iter()
        .take(20)
        .map(|(_, row)| row)
        .collect();

    let mut type_rows: Vec<(u64, String, u64, u64)> = by_type
        .into_iter()
        .map(|(label, (nodes, cells, shared))| (cells, label, nodes, shared))
        .collect();
    type_rows.sort_by(|a, b| b.0.cmp(&a.0));
    let top_storage_types: Vec<serde_json::Value> = type_rows
        .into_iter()
        .take(20)
        .map(|(cells, label, nodes, shared)| {
            serde_json::json!({
                "type_label": label,
                "payload_cells": cells,
                "storage_nodes": nodes,
                "shared_storage_nodes": shared,
            })
        })
        .collect();

    serde_json::json!({
        "accounting_check": {
            "ledger_cells": ledger_cells,
            "ledger_storage_nodes": ledger.storage_node_count(),
            "reachable_root_bindings": reachable_root_bindings,
            "reachable_unique_storage_nodes": global_seen.len(),
            "reachable_unique_cells": reachable_unique_cells,
            "shared_storage_nodes": shared_storage_nodes,
            "shared_payload_cells": shared_payload_cells,
            "ledger_matches_reachable": ledger_cells == reachable_unique_cells,
            "ledger_minus_reachable": ledger_cells as i128 - reachable_unique_cells as i128,
            "storage_nodes_match": ledger.storage_node_count() == global_seen.len(),
        },
        "call_stack_depth": frame_rows.len(),
        "call_stack_top": frame_rows.into_iter().rev().take(32).collect::<Vec<_>>(),
        "top_retained_bindings": top_bindings,
        "top_storage_types": top_storage_types,
    })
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
        let record =
            |value: Value| Value::record("test.record", "test.record", vec![("items", value)]);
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
    pub fn record<S: AsRef<str>>(type_id: &str, name: &str, fields: Vec<(S, Value)>) -> Self {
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

fn integer_in_ssa_bounds(value: i128, bits: u16, signed: bool) -> bool {
    if !(1..=126).contains(&bits) {
        return false;
    }
    if signed {
        let max = (1_i128 << (bits - 1)) - 1;
        let min = -max - 1;
        value >= min && value <= max
    } else {
        value >= 0 && value <= (1_i128 << bits) - 1
    }
}

fn has_unique_field_names(field_names: &[Arc<str>]) -> bool {
    for (idx, field_name) in field_names.iter().enumerate() {
        if field_names[idx + 1..]
            .iter()
            .any(|other| other.as_ref() == field_name.as_ref())
        {
            return false;
        }
    }
    true
}

/// Strictly and recursively validates that a runtime [`Value`] conforms to
/// an admitted SSA [`mncs_model::BodyType`] under the module's declared
/// record and finite schemas. Used to fail closed at untrusted provider
/// boundaries before any output enters a VM frame or is recorded as completed.
pub fn value_matches_ssa_type(
    module: &mncs_model::SsaModule,
    ty: &mncs_model::BodyType,
    value: &Value,
) -> bool {
    matches_ssa_type(module, ty, value, Boundary::Provider)
}

#[derive(Clone, Copy, PartialEq)]
enum Boundary {
    Argument,
    Provider,
}

/// External calls are checked before either engine charges a frame or runs
/// a transition. Internal transfers already have admitted SSA operand types.
pub(crate) fn validate_entry(
    module: &mncs_model::SsaModule,
    index: usize,
    arguments: &[Value],
) -> Result<(), crate::outcome::Outcome> {
    use crate::outcome::Outcome;
    let inputs = &module.functions[index].inputs;
    if arguments.len() != inputs.len() {
        return Err(Outcome::InvalidRequest {
            reason: format!(
                "arity mismatch: {} argument(s) for {} input(s)",
                arguments.len(),
                inputs.len()
            ),
        });
    }
    for (i, (input, value)) in inputs.iter().zip(arguments).enumerate() {
        if !matches_ssa_type(module, &input.ty, value, Boundary::Argument) {
            return Err(Outcome::InvalidRequest {
                reason: format!(
                    "argument {i} does not match input type {}",
                    input.ty.semantic_name()
                ),
            });
        }
    }
    Ok(())
}

fn matches_ssa_type(
    module: &mncs_model::SsaModule,
    ty: &mncs_model::BodyType,
    value: &Value,
    boundary: Boundary,
) -> bool {
    use mncs_model::{BodyType, SequenceBound};
    match ty {
        BodyType::Bool => matches!(value, Value::Boolean(_)),
        BodyType::Named(name) if name == "bool" => matches!(value, Value::Boolean(_)),
        BodyType::Byte => matches!(value, Value::Byte(_)),
        BodyType::Float(float_ty) => {
            float_ty.is_supported()
                // Language traps non-finite arguments at runtime. Provider
                // results must already be finite before entering a frame.
                && matches!(value, Value::FloatBits(bits) if boundary == Boundary::Argument || f64::from_bits(*bits).is_finite())
        }
        BodyType::Integer(int) => {
            let Value::Integer {
                value: raw,
                bits,
                signed,
            } = value
            else {
                return false;
            };
            *bits == u32::from(int.bits)
                && *signed == int.signed
                && integer_in_ssa_bounds(*raw, int.bits, int.signed)
        }
        BodyType::Sequence { element, bound } => {
            let Value::Sequence { elements } = value else {
                return false;
            };
            let len_ok = match bound {
                SequenceBound::Exact(n) => elements.len() == *n as usize,
                _ => elements.len() <= bound.ceiling() as usize,
            };
            len_ok
                && elements
                    .iter()
                    .all(|item| matches_ssa_type(module, element, item, boundary))
        }
        BodyType::Vector { element, lanes } => {
            let Value::Vector { elements } = value else {
                return false;
            };
            elements.len() == *lanes as usize
                && elements
                    .iter()
                    .all(|item| matches_ssa_type(module, element, item, boundary))
        }
        BodyType::Mask { lanes } => {
            matches!(value, Value::Mask { lanes: actual } if actual.len() == *lanes as usize)
        }
        BodyType::Record { identity, .. } => {
            let Value::Record(storage) = value else {
                return false;
            };
            if identity.0 != storage.type_id() {
                return false;
            }
            let Some(schema) = module
                .record_types
                .iter()
                .find(|record| record.identity == *identity)
            else {
                return false;
            };
            if storage.values.len() != schema.fields.len()
                || !has_unique_field_names(&storage.shape.field_names)
            {
                return false;
            }
            schema.fields.iter().all(|(field_name, field_ty)| {
                storage.field(field_name).is_some_and(|field_val| {
                    matches_ssa_type(module, field_ty, field_val, boundary)
                })
            })
        }
        BodyType::Finite { identity, .. } => {
            let Value::Finite(storage) = value else {
                return false;
            };
            if identity.0 != storage.type_id() {
                return false;
            }
            let Some(schema) = module
                .finite_types
                .iter()
                .find(|finite| finite.identity == *identity)
            else {
                return false;
            };
            let Some(variant) = schema.variants.iter().find(|variant| {
                variant.identity.0 == storage.variant_id()
                    && variant.discriminant == storage.discriminant()
            }) else {
                return false;
            };
            if storage.values.len() != variant.payload.len()
                || !has_unique_field_names(&storage.shape.field_names)
            {
                return false;
            }
            variant.payload.iter().all(|(field_name, field_ty)| {
                storage.field(field_name).is_some_and(|field_val| {
                    matches_ssa_type(module, field_ty, field_val, boundary)
                })
            })
        }
        BodyType::Named(_) | BodyType::GenericParam { .. } => false,
    }
}
