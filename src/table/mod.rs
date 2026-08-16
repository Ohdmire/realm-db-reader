mod column;
mod header;
mod row;

use tracing::{debug, instrument};

use crate::RealmFileError;
use crate::array::Array;
use crate::column::Column;
use crate::error::TableError;
pub(crate) use crate::table::column::ColumnAttributes;
use crate::table::header::TableHeader;
pub use crate::table::row::Row;
use crate::value::Value;

/// A view into a single Realm database table.
#[derive(Debug)]
#[allow(unused)]
pub struct Table {
    inner: TableImpl,
    table_number: usize,
}

#[derive(Debug)]
enum TableImpl {
    /// A table in one of the pre-cluster file formats.
    Legacy {
        header: TableHeader,
    },
    /// A table in one of the modern file formats, backed by a cluster tree.
    Modern {
        table: crate::cluster::ClusterTable,
        columns: Vec<Box<dyn Column>>,
    },
}

impl Table {
    /// Construct a legacy table instance from the given Realm array.
    #[instrument(level = "debug")]
    pub(crate) fn build_legacy(array: Array, table_number: usize) -> crate::RealmResult<Self> {
        let header_array = array.get_node(0)?.unwrap();
        let data_array = array.get_node(1)?.unwrap();

        Self::build_from(&header_array, data_array, table_number)
    }

    /// Construct a legacy table instance from the given Realm arrays for the
    /// header and data. This is used primarily by subtables, as their header
    /// and data arrays are in disjointed locations compared to regular tables.
    #[instrument(level = "debug")]
    pub(crate) fn build_from(
        header_array: &Array,
        data_array: Array,
        table_number: usize,
    ) -> crate::RealmResult<Self> {
        let header = TableHeader::build(header_array, &data_array)?;

        let result = Self {
            inner: TableImpl::Legacy { header },
            table_number,
        };

        debug!("data: {:?}", result);
        Ok(result)
    }

    /// Construct a modern (cluster-based) table instance.
    pub(crate) fn build_modern(
        shared: std::sync::Arc<crate::cluster::GroupSharedInfo>,
        table_number: usize,
    ) -> Self {
        let table = crate::cluster::ClusterTable::new(shared, table_number);
        let columns = table.column_specs();

        Self {
            inner: TableImpl::Modern { table, columns },
            table_number,
        }
    }
}

impl Table {
    /// Get the number of the table, starting with 0, within the
    /// [`Group`](`crate::group::Group`).
    ///
    /// Subtables have a table number of [`usize::MAX`].
    pub fn get_table_number(&self) -> usize {
        self.table_number
    }

    /// Get the column specifications for the table.
    pub fn get_column_specs(&self) -> &[Box<dyn Column>] {
        match &self.inner {
            TableImpl::Legacy { header } => header.get_columns(),
            TableImpl::Modern { columns, .. } => columns,
        }
    }

    /// Get the specification for the column with the given number (starting from 0).
    ///
    /// Returns `None` if the column number is out of range.
    pub fn get_column_spec(&self, column_number: usize) -> Option<&dyn Column> {
        self.get_column_specs()
            .get(column_number)
            .map(|c| c.as_ref())
    }

    /// Get the number of rows in the table.
    #[instrument(level = "debug", skip(self))]
    pub fn row_count(&self) -> crate::RealmResult<usize> {
        match &self.inner {
            TableImpl::Legacy { header } => {
                let first_column =
                    header
                        .get_column(0)
                        .ok_or_else(|| RealmFileError::InvalidRealmFile {
                            reason: "No column at index 0: can't load row count".to_string(),
                        })?;
                first_column.count()
            }
            TableImpl::Modern { table, .. } => table.row_count(),
        }
    }

    /// Get the row with the given number (starting from 0).
    #[instrument(level = "debug", skip(self))]
    pub fn get_row(&self, row_number: usize) -> crate::TableResult<Row<'_>> {
        let values = self.load_row(row_number)?;

        let names: Vec<std::borrow::Cow<'_, str>> = match &self.inner {
            TableImpl::Legacy { header } => header
                .get_columns()
                .iter()
                .filter_map(|c| c.name())
                .map(|n| std::borrow::Cow::Borrowed(n))
                .collect(),
            TableImpl::Modern { table, .. } => table
                .column_names()
                .into_iter()
                .map(|n| std::borrow::Cow::Owned(n.unwrap_or_default().to_string()))
                .collect(),
        };

        Ok(Row::new(values, names))
    }

    /// Load the values for the row with the given number (starting from 0).
    #[instrument(level = "debug", skip(self))]
    fn load_row(&self, row_number: usize) -> crate::RealmResult<Vec<Value>> {
        match &self.inner {
            TableImpl::Legacy { header } => {
                let column_count = header.column_count();
                let mut values = Vec::with_capacity(column_count);
                for column_number in 0..column_count {
                    tracing::info!("loading column {column_number} for row {row_number}");
                    values.push(self.load_column(header, column_number, row_number)?);
                }

                Ok(values)
            }
            TableImpl::Modern { table, .. } => table.load_row(row_number),
        }
    }

    /// Determine the row number for the given value in an indexed column.
    /// Note that if there are multiple rows with the same value, this function
    /// will return the first one.
    ///
    /// This is only supported for file format `9.9`. For the modern file
    /// formats (`24`) an error is returned; the column data itself can still
    /// be read with [`get_row`](Self::get_row).
    ///
    /// Returns an error if there is no column with the given name or if the column is not indexed.
    ///
    /// Returns `None` if the value is not found in the indexed column.
    #[instrument(level = "debug", skip(self))]
    pub fn find_row_number_from_indexed_column(
        &self,
        indexed_column_name: &str,
        value: &Value,
    ) -> crate::TableResult<Option<usize>> {
        // Find the column index for the given column name
        let column_spec = self
            .get_column_specs()
            .iter()
            .find(|col| col.name() == Some(indexed_column_name))
            .ok_or_else(|| TableError::ColumnNotFound {
                name: indexed_column_name.to_string(),
            })?;

        if !column_spec.is_indexed() {
            return Err(TableError::ColumnNotIndexed {
                name: indexed_column_name.to_string(),
            });
        }

        let result = column_spec.get_row_number_by_index(value)?;
        Ok(result)
    }

    /// Find and load the row with the given value in an indexed column.
    /// Note that if there are multiple rows with the same value, only the first one is returned.
    ///
    /// Returns an error if there is no column with the given name or if the column is not indexed.
    ///
    /// Returns `None` if the value is not found in the indexed column.
    #[instrument(level = "debug", skip(self))]
    pub fn find_row_from_indexed_column<'a>(
        &'a self,
        indexed_column_name: &str,
        value: &Value,
    ) -> crate::TableResult<Option<Row<'a>>> {
        let Some(row_number) =
            self.find_row_number_from_indexed_column(indexed_column_name, value)?
        else {
            return Ok(None);
        };

        let row = self.get_row(row_number)?;
        Ok(Some(row))
    }

    /// Get all rows in the table.
    #[instrument(level = "debug", skip(self))]
    pub fn get_rows(&self) -> crate::RealmResult<Vec<Row<'_>>> {
        let row_count = self.row_count()?;
        let mut rows = Vec::with_capacity(row_count);

        for i in 0..row_count {
            let row = self.get_row(i).map_err(|e| match e {
                TableError::FileError(err) => err,
                other => RealmFileError::InvalidRealmFile {
                    reason: other.to_string(),
                },
            })?;
            rows.push(row);
        }

        Ok(rows)
    }

    /// Load the value at the specified column and row.
    ///
    /// Panics if the column or row number is out of range.
    #[instrument(level = "debug", skip(self))]
    fn load_column(
        &self,
        header: &TableHeader,
        column_number: usize,
        row_number: usize,
    ) -> crate::RealmResult<Value> {
        let column_spec = header
            .get_column(column_number)
            .unwrap_or_else(|| panic!("Invalid column number {column_number}"));
        let value = column_spec.get(row_number)?;

        debug!(
            "Loaded column {column_number} at row {row_number}: {:?}",
            value
        );

        Ok(value)
    }
}
