//! Reader support for the modern Realm file formats (11 through 24), where
//! tables store their rows in cluster trees keyed by object key.
//!
//! The layout implemented here follows realm-core v14:
//!
//! - The group top array holds the table names (slot 0) and table refs (slot 1).
//! - Each table's top array has 14 slots: the spec (0), the cluster tree root
//!   (2), the table key (3, tagged), and the opposite-table/-column arrays
//!   (7, 8) used to resolve link targets.
//! - The spec holds column types (0), names (1), attributes (2), and column
//!   keys (5). The column keys drive both the cluster slot layout and the
//!   effective column type.
//! - Cluster leaves store the object keys in slot 0 (either a ref to an
//!   unsigned array, or a tagged count for the compact all-defaults form),
//!   followed by one ref-or-zero slot per column, addressed by column key
//!   index + 1.

mod spec;
mod table;
mod value;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use tracing::instrument;

pub(crate) use spec::{Spec, SpecColumn};
pub(crate) use table::ClusterTable;

use crate::array::RealmRef;
use crate::realm::{NodeHeader, NodeView, Realm};
use crate::table::row::{FastBuildHasher, RowSchema};

/// The number of entries in a cluster node before it splits, as a power of two.
/// Standard realm-core builds use `REALM_MAX_BPNODE_SIZE = 1000`, which gives a
/// shift factor of 8 between cluster tree levels.
const NODE_SHIFT_FACTOR: u64 = 8;

/// A column key, as stored in the spec's column key array.
///
/// The 64-bit value packs the column's cluster slot index (bits 0-15), its
/// type (bits 16-21), and its attributes (bits 22-29).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ColKey {
    pub(crate) value: u64,
}

impl ColKey {
    #[inline(always)]
    pub(crate) fn new(value: u64) -> Self {
        Self { value }
    }

    /// The index of the column, used to address its slot in cluster leaves.
    #[inline(always)]
    pub(crate) fn index(&self) -> usize {
        (self.value & 0xFFFF) as usize
    }

    #[inline(always)]
    pub(crate) fn column_type(&self) -> u8 {
        ((self.value >> 16) & 0x3F) as u8
    }

    #[inline(always)]
    pub(crate) fn attributes(&self) -> u8 {
        ((self.value >> 22) & 0xFF) as u8
    }

    #[inline(always)]
    pub(crate) fn is_nullable(&self) -> bool {
        self.attributes() & ATTR_NULLABLE != 0
    }

    #[inline(always)]
    pub(crate) fn is_list(&self) -> bool {
        self.attributes() & ATTR_LIST != 0
    }
}

/// Column attribute bits, matching realm-core's `ColumnAttr`.
pub(crate) const ATTR_INDEXED: u8 = 1 << 0;
pub(crate) const ATTR_NULLABLE: u8 = 1 << 4;
pub(crate) const ATTR_LIST: u8 = 1 << 5;

/// Column type discriminants, matching realm-core's `ColType`.
pub(crate) mod column_types {
    pub const INT: u8 = 0;
    pub const BOOL: u8 = 1;
    pub const STRING: u8 = 2;
    pub const BINARY: u8 = 4;
    pub const MIXED: u8 = 6;
    pub const TIMESTAMP: u8 = 8;
    pub const FLOAT: u8 = 9;
    pub const DOUBLE: u8 = 10;
    pub const LINK: u8 = 12;
    pub const LINK_LIST: u8 = 13;
    pub const BACKLINK: u8 = 14;
    pub const OBJECT_ID: u8 = 15;
    pub const UUID: u8 = 17;
}

/// A single leaf in a cluster tree.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LeafInfo {
    /// Ref to the leaf array itself.
    pub(crate) ref_: RealmRef,
    /// Key offset accumulated over the inner nodes on the path to this leaf.
    pub(crate) offset: u64,
    /// Number of objects in the leaf.
    pub(crate) rows: usize,
    /// `Some(n)` if the leaf is in the compact form: `n` objects with default
    /// values and sequential keys `offset..offset+n`.
    pub(crate) compact: Option<usize>,
    /// Ref to the object key array (slot 0) when `compact` is `None`.
    pub(crate) keys_ref: Option<RealmRef>,
}

/// Walk a cluster tree and collect its leaves.
#[instrument(level = "debug", skip(realm))]
pub(crate) fn collect_leaves(
    realm: &Realm,
    root: RealmRef,
) -> crate::RealmResult<Vec<LeafInfo>> {
    let mut leaves = Vec::new();
    walk_node(realm.bytes(), root, 0, &mut leaves)?;
    Ok(leaves)
}

fn walk_node(
    mmap: &[u8],
    node_ref: RealmRef,
    offset: u64,
    leaves: &mut Vec<LeafInfo>,
) -> crate::RealmResult<()> {
    let node = NodeView::from_ref(mmap, node_ref)?;

    if !node.header.is_inner_bptree() {
        // A leaf. Slot 0 either refs the object key array, or holds a tagged
        // count for the compact form.
        match node.get_ref_or_tagged_value(0) {
            Some(crate::array::RefOrTaggedValue::Ref(keys_ref)) => {
                let keys = NodeView::from_ref(mmap, keys_ref)?;
                leaves.push(LeafInfo {
                    ref_: node_ref,
                    offset,
                    rows: keys.size(),
                    compact: None,
                    keys_ref: Some(keys_ref),
                });
            }
            Some(crate::array::RefOrTaggedValue::TaggedValue(count)) => {
                leaves.push(LeafInfo {
                    ref_: node_ref,
                    offset,
                    rows: count as usize,
                    compact: Some(count as usize),
                    keys_ref: None,
                });
            }
            _ => {
                return Err(crate::RealmFileError::InvalidRealmFile {
                    reason: format!("cluster leaf at {node_ref:?} has an empty slot 0"),
                });
            }
        }
        return Ok(());
    }

    // An inner node. Slot 0 may hold the key offsets array (ref), slots 3+
    // hold the child refs. Slot 1 holds the sub-tree depth as a tagged value.
    let depth = match node.get_ref_or_tagged_value(1) {
        Some(crate::array::RefOrTaggedValue::TaggedValue(depth)) => depth,
        _ => {
            return Err(crate::RealmFileError::InvalidRealmFile {
                reason: format!("cluster node at {node_ref:?} has no sub-tree depth"),
            });
        }
    };

    let keys = match node.get_ref(0) {
        Some(keys_ref) => Some(NodeView::from_ref(mmap, keys_ref)?),
        None => None,
    };
    let child_count = node.size().saturating_sub(3);

    for child_index in 0..child_count {
        let Some(child_ref) = node.get_ref(3 + child_index) else {
            continue;
        };

        let child_offset = match keys {
            Some(keys) => keys.get(child_index),
            None => (child_index as u64) << (depth * NODE_SHIFT_FACTOR),
        };

        walk_node(mmap, child_ref, offset + child_offset, leaves)?;
    }

    Ok(())
}

/// A table's cluster leaves in row order, with the row offset covered by each
/// leaf. Built once per table and cached in [`TableSharedInfo`].
#[derive(Debug)]
pub(crate) struct LeavesData {
    pub(crate) leaves: Vec<LeafInfo>,
    /// Row number of the first row of each leaf.
    pub(crate) offsets: Vec<usize>,
    pub(crate) total_rows: usize,
}

/// Entry for a single non-empty leaf in [`KeyRowIndex::PerLeaf`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct KeyLeafEntry {
    min_key: i64,
    max_key: i64,
    offset: u64,
    row_offset: usize,
    rows: usize,
    /// True when keys in this leaf are contiguous (`min_key..=max_key`),
    /// either because the leaf is compact or because `max_key - min_key == rows - 1`.
    is_dense: bool,
    payload_start: usize,
    payload_len: usize,
    width: u8,
}

/// Fast index mapping object keys to row numbers for link resolution.
///
/// Built in O(num_leaves) time and memory in the common case (instead of
/// scanning every row and populating a per-row `HashMap`).
#[derive(Debug)]
pub(crate) enum KeyRowIndex {
    /// Every row has `obj_key == row_number` (`0..total_rows`).
    Identity { total_rows: usize },
    /// Monotonic leaf key ranges; binary-searches the leaf then reads directly
    /// from the mmap.
    PerLeaf { leaves: Vec<KeyLeafEntry> },
    /// Defensive fallback if leaf key ranges were ever non-monotonic.
    Map(HashMap<i64, usize, FastBuildHasher>),
}

impl KeyRowIndex {
    fn build(realm: &Realm, leaves_data: &LeavesData) -> crate::RealmResult<Self> {
        if leaves_data.total_rows == 0 {
            return Ok(Self::Identity { total_rows: 0 });
        }

        let is_identity = leaves_data
            .leaves
            .iter()
            .zip(&leaves_data.offsets)
            .all(|(leaf, &row_off)| leaf.compact.is_some() && leaf.offset == row_off as u64);
        if is_identity {
            return Ok(Self::Identity {
                total_rows: leaves_data.total_rows,
            });
        }

        let mmap = realm.bytes();
        let mut entries = Vec::with_capacity(leaves_data.leaves.len());
        let mut prev_max: Option<i64> = None;
        let mut monotonic = true;

        for (leaf, &row_offset) in leaves_data.leaves.iter().zip(&leaves_data.offsets) {
            if leaf.rows == 0 {
                continue;
            }

            let entry = if leaf.compact.is_some() {
                let min_key = leaf.offset as i64;
                let max_key = leaf.offset as i64 + (leaf.rows as i64 - 1);
                KeyLeafEntry {
                    min_key,
                    max_key,
                    offset: leaf.offset,
                    row_offset,
                    rows: leaf.rows,
                    is_dense: true,
                    payload_start: 0,
                    payload_len: 0,
                    width: 0,
                }
            } else {
                let keys_ref = leaf.keys_ref.ok_or_else(|| {
                    crate::RealmFileError::InvalidRealmFile {
                        reason: format!("cluster leaf at {:?} has no key array", leaf.ref_),
                    }
                })?;
                let key_node = NodeView::from_ref(mmap, keys_ref)?;
                let min_key = leaf.offset as i64 + key_node.get(0) as i64;
                let max_key = leaf.offset as i64 + key_node.get(leaf.rows - 1) as i64;
                // Since keys within a cluster leaf are strictly increasing,
                // `max_key - min_key == rows - 1` iff every key is `min_key + i`.
                let is_dense = max_key - min_key == (leaf.rows as i64 - 1);
                KeyLeafEntry {
                    min_key,
                    max_key,
                    offset: leaf.offset,
                    row_offset,
                    rows: leaf.rows,
                    is_dense,
                    payload_start: keys_ref.to_offset() + NodeHeader::SIZE,
                    payload_len: key_node.payload.len(),
                    width: key_node.width(),
                }
            };

            if entry.max_key < entry.min_key {
                monotonic = false;
                break;
            }
            if let Some(prev) = prev_max {
                if entry.min_key <= prev {
                    monotonic = false;
                    break;
                }
            }
            prev_max = Some(entry.max_key);
            entries.push(entry);
        }

        if monotonic {
            if let (Some(first), Some(last)) = (entries.first(), entries.last()) {
                if first.min_key == 0 && last.max_key == (leaves_data.total_rows as i64 - 1) {
                    return Ok(Self::Identity {
                        total_rows: leaves_data.total_rows,
                    });
                }
            }
            return Ok(Self::PerLeaf { leaves: entries });
        }

        // Fallback: build a fast hash map over all keys.
        let mut map =
            HashMap::with_capacity_and_hasher(leaves_data.total_rows, FastBuildHasher);
        let mut row = 0usize;
        for leaf in &leaves_data.leaves {
            if let Some(count) = leaf.compact {
                for i in 0..count {
                    map.insert(leaf.offset as i64 + i as i64, row);
                    row += 1;
                }
            } else if let Some(keys_ref) = leaf.keys_ref {
                let key_node = NodeView::from_ref(mmap, keys_ref)?;
                let width = key_node.width();
                for i in 0..key_node.size() {
                    let k = leaf.offset as i64
                        + crate::utils::read_array_value(key_node.payload, width, i) as i64;
                    map.insert(k, row);
                    row += 1;
                }
            }
        }
        Ok(Self::Map(map))
    }

    #[inline]
    pub(crate) fn lookup(&self, mmap: &[u8], obj_key: i64) -> Option<usize> {
        match self {
            Self::Identity { total_rows } => {
                if obj_key >= 0 && (obj_key as usize) < *total_rows {
                    Some(obj_key as usize)
                } else {
                    None
                }
            }
            Self::PerLeaf { leaves } => {
                let pos = leaves.partition_point(|e| e.min_key <= obj_key);
                if pos == 0 {
                    return None;
                }
                let entry = &leaves[pos - 1];
                if obj_key > entry.max_key {
                    return None;
                }
                if entry.is_dense {
                    let idx = (obj_key - entry.min_key) as usize;
                    return Some(entry.row_offset + idx);
                }
                let target = obj_key as u64 - entry.offset;
                let payload = &mmap[entry.payload_start..entry.payload_start + entry.payload_len];
                let idx = crate::utils::lower_bound(payload, entry.width, entry.rows, target);
                if idx < entry.rows
                    && crate::utils::read_array_value(payload, entry.width, idx) == target
                {
                    Some(entry.row_offset + idx)
                } else {
                    None
                }
            }
            Self::Map(map) => map.get(&obj_key).copied(),
        }
    }
}

/// Information about a table, shared between all [`ClusterTable`] instances of
/// a group so that links and link lists can be resolved to row numbers.
#[derive(Debug)]
#[allow(dead_code)] // table_number/table_key document the layout and aid debugging
pub(crate) struct TableSharedInfo {
    /// The table's number (position in the group).
    pub(crate) table_number: usize,
    /// The table's key, as stored in the table top array (slot 3).
    pub(crate) table_key: u32,
    /// The ref of the table's top array.
    pub(crate) top_ref: RealmRef,
    /// The ref of the cluster tree root.
    pub(crate) cluster_root: RealmRef,
    /// The parsed spec.
    pub(crate) spec: Spec,
    /// Pre-filtered value columns (excluding backlinks), with `link_target`
    /// already resolved.
    pub(crate) value_columns: Vec<SpecColumn>,
    /// Shared row schema for all rows loaded from this table.
    pub(crate) row_schema: Arc<RowSchema>,
    /// The cluster leaves, built on first use. Without this cache, every row
    /// access would re-walk the entire cluster tree.
    pub(crate) leaves: OnceLock<LeavesData>,
    /// Fast `ObjKey -> row_number` index, built on first link resolution.
    pub(crate) key_index: OnceLock<KeyRowIndex>,
}

impl TableSharedInfo {
    /// Get (or build) the cached cluster leaves for this table.
    #[inline]
    pub(crate) fn leaves_data(&self, realm: &Realm) -> crate::RealmResult<&LeavesData> {
        if let Some(data) = self.leaves.get() {
            return Ok(data);
        }

        let leaves = collect_leaves(realm, self.cluster_root)?;
        let mut offsets = Vec::with_capacity(leaves.len());
        let mut total = 0;
        for leaf in &leaves {
            offsets.push(total);
            total += leaf.rows;
        }
        let data = LeavesData {
            leaves,
            offsets,
            total_rows: total,
        };
        let _ = self.leaves.set(data);
        Ok(self.leaves.get().unwrap())
    }

    #[inline]
    pub(crate) fn key_index(&self, realm: &Realm) -> crate::RealmResult<&KeyRowIndex> {
        if let Some(index) = self.key_index.get() {
            return Ok(index);
        }

        let leaves = self.leaves_data(realm)?;
        let index = KeyRowIndex::build(realm, leaves)?;
        let _ = self.key_index.set(index);
        Ok(self.key_index.get().unwrap())
    }
}

/// Group-wide shared context for the modern file formats.
#[derive(Debug)]
#[allow(dead_code)] // table_keys is kept for debugging layout
pub(crate) struct GroupSharedInfo {
    pub(crate) realm: Arc<Realm>,
    pub(crate) tables: Vec<TableSharedInfo>,
    /// Table key to table number.
    pub(crate) table_keys: HashMap<u32, usize>,
}
