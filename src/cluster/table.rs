//! The modern (cluster-based) table implementation.

use std::sync::Arc;

use tracing::instrument;

use crate::array::RealmRef;
use crate::cluster::value::LeafColumnDecoder;
use crate::cluster::{GroupSharedInfo, LeafInfo, LeavesData, Spec, SpecColumn, TableSharedInfo};
use crate::column::Column;
use crate::realm::{NodeView, Realm};
use crate::table::row::{Row, RowSchema};
use crate::value::Value;

/// A table in a Realm database using one of the modern file formats, where
/// rows are stored in a cluster tree keyed by object key.
#[derive(Debug)]
pub(crate) struct ClusterTable {
    shared: Arc<GroupSharedInfo>,
    table_number: usize,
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
        let mmap = realm.bytes();
        let mut tables = Vec::with_capacity(table_refs.len());
        let mut table_keys = std::collections::HashMap::with_capacity(table_refs.len());

        for (table_number, raw_ref) in table_refs.iter().enumerate() {
            let top_ref = RealmRef::new(*raw_ref as usize);
            let top = NodeView::from_ref(mmap, top_ref)?;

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
            let value_columns: Vec<SpecColumn> = spec
                .columns
                .iter()
                .filter(|c| c.col_key.column_type() != crate::cluster::column_types::BACKLINK)
                .cloned()
                .collect();
            let row_schema = Arc::new(RowSchema::new(
                value_columns
                    .iter()
                    .map(|c| c.name.clone().unwrap_or_default())
                    .collect(),
            ));

            tables.push(TableSharedInfo {
                table_number,
                table_key,
                top_ref,
                cluster_root,
                spec,
                value_columns,
                row_schema,
                leaves: Default::default(),
                key_index: Default::default(),
            });
            table_keys.insert(table_key, table_number);
        }

        // Resolve link targets once and store them directly on SpecColumn.
        for table in &mut tables {
            let top = NodeView::from_ref(mmap, table.top_ref)?;
            let Some(opposite_ref) = top.get_ref(7) else {
                continue;
            };
            let opposite = NodeView::from_ref(mmap, opposite_ref)?;
            let opp_size = opposite.size();

            for col in &mut table.spec.columns {
                let slot = col.col_key.index();
                if slot < opp_size {
                    let target_key = opposite.get(slot) as u32;
                    if let Some(&target_number) = table_keys.get(&target_key) {
                        col.link_target = Some(target_number);
                    }
                }
            }
            for col in &mut table.value_columns {
                let slot = col.col_key.index();
                if slot < opp_size {
                    let target_key = opposite.get(slot) as u32;
                    if let Some(&target_number) = table_keys.get(&target_key) {
                        col.link_target = Some(target_number);
                    }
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

    #[inline(always)]
    fn info(&self) -> &TableSharedInfo {
        &self.shared.tables[self.table_number]
    }

    /// Get the cached cluster leaves of this table, walking the cluster tree
    /// only on the first access.
    #[inline]
    fn leaves(&self) -> crate::RealmResult<&LeavesData> {
        self.info().leaves_data(&self.shared.realm)
    }

    #[inline]
    fn locate<'a>(
        &self,
        leaves: &'a LeavesData,
        row: usize,
    ) -> crate::RealmResult<(&'a LeafInfo, usize)> {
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

    #[inline]
    pub(crate) fn row_count(&self) -> crate::RealmResult<usize> {
        Ok(self.leaves()?.total_rows)
    }

    #[inline]
    pub(crate) fn load_row(&self, row_number: usize) -> crate::RealmResult<Row<'_>> {
        let info = self.info();
        let leaves = info.leaves_data(&self.shared.realm)?;
        let (leaf, index) = self.locate(leaves, row_number)?;
        let leaf_node = NodeView::from_ref(self.shared.realm.bytes(), leaf.ref_)?;

        let value_columns = &info.value_columns;
        let mut values = Vec::with_capacity(value_columns.len());
        for column in value_columns {
            values.push(Some(crate::cluster::value::decode_value(
                &self.shared,
                self.table_number,
                leaf_node,
                column,
                index,
            )?));
        }
        Ok(Row::from_schema(&info.row_schema, values, Vec::new()))
    }

    /// Load all rows in the table leaf-by-leaf. Each leaf and its per-column
    /// arrays are parsed once for all rows in the leaf (typically up to 1000).
    pub(crate) fn load_rows(&self) -> crate::RealmResult<Vec<Row<'_>>> {
        let info = self.info();
        let leaves = info.leaves_data(&self.shared.realm)?;
        let value_columns = &info.value_columns;
        let col_count = value_columns.len();
        let mmap = self.shared.realm.bytes();

        let mut rows = Vec::with_capacity(leaves.total_rows);
        let mut decoders = Vec::with_capacity(col_count);

        for leaf in &leaves.leaves {
            if leaf.rows == 0 {
                continue;
            }
            let leaf_node = NodeView::from_ref(mmap, leaf.ref_)?;
            decoders.clear();
            for column in value_columns {
                decoders.push(LeafColumnDecoder::prepare(
                    &self.shared,
                    self.table_number,
                    leaf_node,
                    column,
                )?);
            }

            for row_in_leaf in 0..leaf.rows {
                let mut values = Vec::with_capacity(col_count);
                for decoder in &decoders {
                    values.push(Some(decoder.decode(row_in_leaf)?));
                }
                rows.push(Row::from_schema(&info.row_schema, values, Vec::new()));
            }
        }

        Ok(rows)
    }

    pub(crate) fn column_specs(&self) -> Vec<Box<dyn Column>> {
        self.info()
            .value_columns
            .iter()
            .enumerate()
            .map(|(value_col_idx, c)| {
                Box::new(ClusterColumn {
                    table: ClusterTable::new(Arc::clone(&self.shared), self.table_number),
                    value_col_idx,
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
    value_col_idx: usize,
    name: Option<String>,
    nullable: bool,
    indexed: bool,
}

impl Column for ClusterColumn {
    fn get(&self, index: usize) -> crate::RealmResult<Value> {
        let info = self.table.info();
        let leaves = info.leaves_data(&self.table.shared.realm)?;
        let (leaf, leaf_index) = self.table.locate(leaves, index)?;
        let leaf_node = NodeView::from_ref(self.table.shared.realm.bytes(), leaf.ref_)?;
        let column = &info.value_columns[self.value_col_idx];

        crate::cluster::value::decode_value(
            &self.table.shared,
            self.table.table_number,
            leaf_node,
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
