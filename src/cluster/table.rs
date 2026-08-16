//! The modern (cluster-based) table implementation.

use std::sync::Arc;

use tracing::instrument;

use crate::array::{Array, RealmRef};
use crate::cluster::{GroupSharedInfo, LeafInfo, Spec, SpecColumn, TableSharedInfo, collect_leaves};
use crate::column::Column;
use crate::realm::Realm;
use crate::traits::Node;
use crate::value::Value;

/// A table in a Realm database using one of the modern file formats, where
/// rows are stored in a cluster tree keyed by object key.
#[derive(Debug)]
pub(crate) struct ClusterTable {
    shared: Arc<GroupSharedInfo>,
    table_number: usize,
}

/// Bookkeeping for one table: the cluster leaves, with the row range covered
/// by each leaf.
#[derive(Debug)]
struct Leaves {
    leaves: Vec<LeafInfo>,
    offsets: Vec<usize>,
    total_rows: usize,
}

impl ClusterTable {
    /// Build the shared info for all tables in a group.
    ///
    /// The table refs array of the group holds one ref per table; each table
    /// top array provides the spec (slot 0), cluster root (slot 2), table key
    /// (slot 3, tagged), and opposite-table array (slot 7).
    #[instrument(level = "debug", skip(realm))]
    pub(crate) fn build_shared_info(
        realm: Arc<Realm>,
        table_refs: &[u64],
    ) -> crate::RealmResult<Arc<GroupSharedInfo>> {
        let mut tables = Vec::with_capacity(table_refs.len());
        let mut table_keys = std::collections::HashMap::new();

        for (table_number, raw_ref) in table_refs.iter().enumerate() {
            let top_ref = RealmRef::new(*raw_ref as usize);
            let top = Array::from_ref(Arc::clone(&realm), top_ref)?;

            let spec_ref = top
                .get_ref(0)
                .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
                    reason: format!("table {table_number} has no spec"),
                })?;
            let cluster_root = top
                .get_ref(2)
                .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
                    reason: format!("table {table_number} has no cluster tree"),
                })?;

            let table_key = match top.get_ref_or_tagged_value(3) {
                Some(crate::array::RefOrTaggedValue::TaggedValue(key)) => key as u32,
                _ => 0,
            };

            let spec = Spec::parse(Arc::clone(&realm), spec_ref)?;

            tables.push(TableSharedInfo {
                table_number,
                table_key,
                top_ref,
                cluster_root,
                spec,
                link_targets: Default::default(),
                row_keys: Default::default(),
                key_rows: Default::default(),
            });
            table_keys.insert(table_key, table_number);
        }

        // Resolve link targets: the opposite-table array (slot 7) of a table
        // holds the target table's key at the link column's slot index.
        for table in &mut tables {
            let top = Array::from_ref(Arc::clone(&realm), table.top_ref)?;
            let Some(opposite_ref) = top.get_ref(7) else {
                continue;
            };
            let opposite = Array::from_ref(Arc::clone(&realm), opposite_ref)?;

            for slot in 0..opposite.size() {
                let target_key = opposite.get(slot) as u32;
                if let Some(&target_number) = table_keys.get(&target_key) {
                    table.link_targets.insert(slot, target_number);
                }
            }
        }

        Ok(Arc::new(GroupSharedInfo {
            realm,
            tables,
            table_keys,
        }))
    }

    pub(crate) fn new(shared: Arc<GroupSharedInfo>, table_number: usize) -> Self {
        Self {
            shared,
            table_number,
        }
    }

    fn info(&self) -> &TableSharedInfo {
        &self.shared.tables[self.table_number]
    }

    fn leaves(&self) -> crate::RealmResult<Leaves> {
        let leaves = collect_leaves(&self.shared.realm, self.info().cluster_root)?;
        let mut offsets = Vec::with_capacity(leaves.len());
        let mut total = 0;
        for leaf in &leaves {
            offsets.push(total);
            total += leaf.rows;
        }
        Ok(Leaves {
            leaves,
            offsets,
            total_rows: total,
        })
    }

    fn locate<'a>(&self, leaves: &'a Leaves, row: usize) -> crate::RealmResult<(&'a LeafInfo, usize)> {
        let position = leaves
            .offsets
            .partition_point(|&offset| offset <= row)
            .saturating_sub(1);
        let leaf = &leaves.leaves[position];
        let index = row - leaves.offsets[position];
        if index >= leaf.rows {
            return Err(crate::RealmFileError::InvalidRealmFile {
                reason: format!("row {row} out of bounds for table {}", self.table_number),
            });
        }
        Ok((leaf, index))
    }

    pub(crate) fn row_count(&self) -> crate::RealmResult<usize> {
        Ok(self.leaves()?.total_rows)
    }

    pub(crate) fn columns(&self) -> &[SpecColumn] {
        &self.info().spec.columns
    }

    /// Columns that contribute a named value to rows (everything except
    /// backlinks).
    fn value_columns(&self) -> impl Iterator<Item = &SpecColumn> {
        self.columns()
            .iter()
            .filter(|c| c.col_key.column_type() != crate::cluster::column_types::BACKLINK)
    }

    pub(crate) fn column_names(&self) -> Vec<Option<&str>> {
        self.value_columns().map(|c| c.name.as_deref()).collect()
    }

    pub(crate) fn load_row(&self, row_number: usize) -> crate::RealmResult<Vec<Value>> {
        let leaves = self.leaves()?;
        let (leaf, index) = self.locate(&leaves, row_number)?;

        let mut values = Vec::new();
        for column in self.value_columns() {
            values.push(crate::cluster::value::decode_value(
                &self.shared,
                self.table_number,
                leaf,
                column,
                index,
            )?);
        }
        Ok(values)
    }

    pub(crate) fn column_specs(&self) -> Vec<Box<dyn Column>> {
        self.value_columns()
            .map(|c| {
                Box::new(ClusterColumn {
                    table: ClusterTable::new(Arc::clone(&self.shared), self.table_number),
                    slot: c.col_key.index(),
                    name: c.name.clone(),
                    nullable: c.col_key.is_nullable(),
                    indexed: c.col_key.attributes() & crate::cluster::ATTR_INDEXED != 0,
                }) as Box<dyn Column>
            })
            .collect()
    }
}

/// A [`Column`] implementation backed by a cluster leaf slot.
#[derive(Debug)]
struct ClusterColumn {
    table: ClusterTable,
    slot: usize,
    name: Option<String>,
    nullable: bool,
    indexed: bool,
}

impl Column for ClusterColumn {
    fn get(&self, index: usize) -> crate::RealmResult<Value> {
        let leaves = self.table.leaves()?;
        let (leaf, leaf_index) = self.table.locate(&leaves, index)?;

        let slot = self.slot;
        let column = self
            .table
            .columns()
            .iter()
            .find(|c| c.col_key.index() == slot)
            .ok_or_else(|| crate::RealmFileError::InvalidRealmFile {
                reason: format!("no column with slot {slot}"),
            })?;

        crate::cluster::value::decode_value(
            &self.table.shared,
            self.table.table_number,
            leaf,
            column,
            leaf_index,
        )
    }

    fn is_null(&self, index: usize) -> crate::RealmResult<bool> {
        Ok(matches!(self.get(index)?, Value::None))
    }

    fn count(&self) -> crate::RealmResult<usize> {
        self.table.row_count()
    }

    fn nullable(&self) -> bool {
        self.nullable
    }

    fn is_indexed(&self) -> bool {
        self.indexed
    }

    fn get_row_number_by_index(&self, _lookup_value: &Value) -> crate::RealmResult<Option<usize>> {
        Err(crate::RealmFileError::Unsupported {
            reason: "searching indexed columns is not supported for the modern file formats"
                .to_string(),
        }
        .into())
    }

    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}
