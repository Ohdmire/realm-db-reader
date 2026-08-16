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

use crate::array::{Array, RealmRef};
use crate::realm::Realm;
use crate::traits::Node;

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
    pub(crate) fn new(value: u64) -> Self {
        Self { value }
    }

    /// The index of the column, used to address its slot in cluster leaves.
    pub(crate) fn index(&self) -> usize {
        (self.value & 0xFFFF) as usize
    }

    pub(crate) fn column_type(&self) -> u8 {
        ((self.value >> 16) & 0x3F) as u8
    }

    pub(crate) fn attributes(&self) -> u8 {
        ((self.value >> 22) & 0xFF) as u8
    }

    pub(crate) fn is_nullable(&self) -> bool {
        self.attributes() & ATTR_NULLABLE != 0
    }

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
#[derive(Debug)]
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
}

/// Walk a cluster tree and collect its leaves.
#[instrument(level = "debug", skip(realm))]
pub(crate) fn collect_leaves(
    realm: &Arc<Realm>,
    root: RealmRef,
) -> crate::RealmResult<Vec<LeafInfo>> {
    let mut leaves = Vec::new();
    walk_node(realm, root, 0, &mut leaves)?;
    Ok(leaves)
}

fn walk_node(
    realm: &Arc<Realm>,
    node_ref: RealmRef,
    offset: u64,
    leaves: &mut Vec<LeafInfo>,
) -> crate::RealmResult<()> {
    let node = Array::from_ref(Arc::clone(realm), node_ref)?;

    if !node.node.header.is_inner_bptree() {
        // A leaf. Slot 0 either refs the object key array, or holds a tagged
        // count for the compact form.
        match node.get_ref_or_tagged_value(0) {
            Some(crate::array::RefOrTaggedValue::Ref(keys_ref)) => {
                let keys = Array::from_ref(Arc::clone(realm), keys_ref)?;
                leaves.push(LeafInfo {
                    ref_: node_ref,
                    offset,
                    rows: keys.size(),
                    compact: None,
                });
            }
            Some(crate::array::RefOrTaggedValue::TaggedValue(count)) => {
                leaves.push(LeafInfo {
                    ref_: node_ref,
                    offset,
                    rows: count as usize,
                    compact: Some(count as usize),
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
        Some(keys_ref) => Some(Array::from_ref(Arc::clone(realm), keys_ref)?),
        None => None,
    };
    let child_count = node.size().saturating_sub(3);

    for child_index in 0..child_count {
        let Some(child_ref) = node.get_ref(3 + child_index) else {
            continue;
        };

        let child_offset = match &keys {
            Some(keys) => keys.get(child_index),
            None => (child_index as u64) << (depth as u64 * NODE_SHIFT_FACTOR),
        };

        walk_node(realm, child_ref, offset + child_offset, leaves)?;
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
    /// Cluster slot index of link columns, mapped to the table number of the
    /// link target. Derived from the opposite-table array (table top slot 7).
    pub(crate) link_targets: HashMap<usize, usize>,
    /// The cluster leaves, built on first use. Without this cache, every row
    /// access would re-walk the entire cluster tree.
    pub(crate) leaves: OnceLock<Arc<LeavesData>>,
    /// Object keys in row order, built on first use.
    pub(crate) row_keys: OnceLock<Arc<Vec<i64>>>,
    /// Reverse of [`Self::row_keys`], built on first use.
    pub(crate) key_rows: OnceLock<Arc<HashMap<i64, usize>>>,
}

impl TableSharedInfo {
    /// Get (or build) the cached cluster leaves for this table.
    pub(crate) fn leaves_data(
        &self,
        realm: &Arc<Realm>,
    ) -> crate::RealmResult<Arc<LeavesData>> {
        if let Some(data) = self.leaves.get() {
            return Ok(Arc::clone(data));
        }

        let leaves = collect_leaves(realm, self.cluster_root)?;
        let mut offsets = Vec::with_capacity(leaves.len());
        let mut total = 0;
        for leaf in &leaves {
            offsets.push(total);
            total += leaf.rows;
        }
        let data = Arc::new(LeavesData {
            leaves,
            offsets,
            total_rows: total,
        });
        _ = self.leaves.set(Arc::clone(&data));
        Ok(data)
    }

    pub(crate) fn keys(&self, realm: &Arc<Realm>) -> crate::RealmResult<Arc<Vec<i64>>> {
        if let Some(keys) = self.row_keys.get() {
            return Ok(Arc::clone(keys));
        }

        let mut keys = Vec::new();
        for leaf in &self.leaves_data(realm)?.leaves {
            if let Some(count) = leaf.compact {
                keys.extend((0..count as i64).map(|i| leaf.offset as i64 + i));
                continue;
            }

            let leaf_array = Array::from_ref(Arc::clone(realm), leaf.ref_)?;
            let keys_ref = leaf_array
                .get_ref(0)
                .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
                    reason: format!("cluster leaf at {:?} has no key array", leaf.ref_),
                })?;
            let key_array = Array::from_ref(Arc::clone(realm), keys_ref)?;

            for i in 0..key_array.size() {
                keys.push(leaf.offset as i64 + key_array.get(i) as i64);
            }
        }

        let keys = Arc::new(keys);
        _ = self.row_keys.set(Arc::clone(&keys));
        Ok(keys)
    }

    pub(crate) fn key_rows(&self, realm: &Arc<Realm>) -> crate::RealmResult<Arc<HashMap<i64, usize>>> {
        if let Some(map) = self.key_rows.get() {
            return Ok(Arc::clone(map));
        }

        let map = self
            .keys(realm)?
            .iter()
            .enumerate()
            .map(|(row, key)| (*key, row))
            .collect();
        let map = Arc::new(map);
        _ = self.key_rows.set(Arc::clone(&map));
        Ok(map)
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
